//! Object and array literal lowering.
//!
//! # Contents
//! - [`compile_object_literal`] emits a static property prefix and the remaining
//!   definitions in source order. A method needing home keeps its own scope.
//! - [`compile_array_literal`] — lowers array literals; one whose every
//!   element is a primitive constant or a hole becomes a boilerplate.
//!
//! # Invariants
//! - Capture analysis decides whether the object needs a home context.
//! - Only methods and accessors capture the new home. Keys, data values
//!   and spreads retain their surrounding home.
//! - Each property key is evaluated before its value.
//! - A mixed array consumes its folded prefix as registers. Only an entirely
//!   constant array uses a shared boilerplate.
//!
//! # See also
//! - [`super`] — expression dispatch and shared helpers.

use crate::value_list::ValueList;
use crate::*;
use otter_bytecode::BoilerplateElement;
use oxc_ast::ast::{
    ArrayExpression, ArrayExpressionElement, ObjectExpression, ObjectPropertyKind, PropertyKey,
    PropertyKind,
};

pub(crate) fn compile_array_literal(
    cx: &mut Compiler,
    arr: &ArrayExpression<'_>,
) -> Result<u16, CompileError> {
    const MAX_BOILERPLATE_ELEMENTS: usize = 1 << 16;
    let span = (arr.span.start, arr.span.end);
    let count = arr.elements.len();
    let mut remaining = arr.elements.as_slice();
    let mut prefix = Vec::new();
    if (1..=MAX_BOILERPLATE_ELEMENTS).contains(&count) {
        while let Some((element, rest)) = remaining.split_first()
            && let Some(value) = array_constant(&cx.module, element)
        {
            prefix.push(value);
            remaining = rest;
        }
        if prefix.len() == count {
            let boilerplate = cx
                .module
                .intern_constant(Constant::ArrayBoilerplate { elements: prefix });
            let dst = cx.alloc_scratch();
            cx.emit(
                Op::NewArrayBoilerplate,
                [Operand::Register(dst), Operand::ConstIndex(boilerplate)],
                span,
            );
            return Ok(dst);
        }
    }
    let mut values = ValueList::new(cx, count, span);
    for value in prefix {
        let reg = super::literal::emit_array_constant(cx, value, span);
        values.push(cx, reg, span);
    }
    for element in remaining {
        match element {
            ArrayExpressionElement::SpreadElement(s) => values.spread(cx, s, span)?,
            ArrayExpressionElement::Elision(_) => {
                let hole = super::literal::emit_array_constant(cx, BoilerplateElement::Hole, span);
                values.push(cx, hole, span);
            }
            other => values.element(cx, other.to_expression(), span)?,
        }
    }
    Ok(values.materialize(cx, span))
}

fn array_constant(
    module: &ModuleBuilder,
    element: &ArrayExpressionElement<'_>,
) -> Option<BoilerplateElement> {
    use oxc_ast::ast::{ArrayExpressionElement as Element, UnaryOperator};
    Some(match element {
        Element::Elision(_) => BoilerplateElement::Hole,
        Element::NumericLiteral(lit) => BoilerplateElement::Number {
            bits: lit.value.to_bits(),
        },
        Element::StringLiteral(lit) => BoilerplateElement::String {
            utf16: module.string_units_for(lit),
        },
        Element::BooleanLiteral(lit) => BoilerplateElement::Boolean { value: lit.value },
        Element::NullLiteral(_) => BoilerplateElement::Null,
        Element::UnaryExpression(unary) => match (&unary.operator, &unary.argument) {
            (UnaryOperator::UnaryNegation, Expression::NumericLiteral(lit)) => {
                BoilerplateElement::Number {
                    bits: (-lit.value).to_bits(),
                }
            }
            (
                UnaryOperator::Void,
                Expression::NumericLiteral(_)
                | Expression::StringLiteral(_)
                | Expression::BooleanLiteral(_)
                | Expression::NullLiteral(_),
            ) => BoilerplateElement::Undefined,
            _ => return None,
        },
        _ => return None,
    })
}

pub(crate) fn compile_object_literal(
    cx: &mut Compiler,
    obj: &ObjectExpression<'_>,
) -> Result<u16, CompileError> {
    let span = (obj.span.start, obj.span.end);
    let needs_home = cx.capture.object_needs_home(obj.span.start);
    let mut remaining = obj.properties.as_slice();
    let dst = cx.alloc_scratch();
    let mark = cx.scratch;
    if !needs_home && !remaining.is_empty() {
        let capacity = remaining.len().min(STATIC_OBJECT_LITERAL_MAX_KEYS);
        let mut keys = Vec::with_capacity(capacity);
        let mut values = otter_bytecode::wordcode::RegisterListBuilder::default();
        while keys.len() < capacity
            && let Some((ObjectPropertyKind::ObjectProperty(p), rest)) = remaining.split_first()
            && let Some(key) = static_key(&cx.module, p)
            && !keys.contains(&key)
        {
            let key_span = (p.span.start, p.span.end);
            let value = compile_property_value(
                cx,
                p,
                Some(key),
                super::ResultUse::Read(Some(span.1)),
                key_span,
            )?;
            keys.push(key);
            values.push(value);
            remaining = rest;
        }
        if !keys.is_empty() {
            let first = cx.module.push_string_constant_run(&keys);
            cx.emit_variadic(
                Op::NewObjectLiteral,
                &[Operand::Register(dst), Operand::ConstIndex(first)],
                &values,
                span,
            );
            cx.reset_scratch(mark);
            if remaining.is_empty() {
                return Ok(dst);
            }
        }
    }
    if remaining.len() == obj.properties.len() {
        cx.emit(Op::NewObject, [Operand::Register(dst)], span);
    }

    // §13.2.5.5 PropertyDefinitionEvaluation — concise method, getter
    // and setter definitions in an object literal receive
    // [[HomeObject]] = the object being constructed, so any `super`
    // reference inside their bodies walks one hop up the object's
    // own [[Prototype]] chain. Install the `%home` binding in a fresh
    // `ObjectHome` scope slot so inner method bodies resolve it by name —
    // same mechanism the class lowering uses
    // (see `crate::class::declare_home`).
    // <https://tc39.es/ecma262/#sec-object-initializer-runtime-semantics-propertydefinitionevaluation>
    // <https://tc39.es/ecma262/#sec-makemethod>
    let mut home = if needs_home {
        cx.enter_scope(otter_bytecode::ScopeKind::ObjectHome);
        crate::class::declare_home(cx, dst, span)?;
        cx.scopes.pop()
    } else {
        None
    };
    // The destination and any home context stay live across definitions.
    let prop_mark = cx.scratch;
    let mut seen_proto = false;
    for prop in remaining {
        cx.reset_scratch(prop_mark);
        match prop {
            ObjectPropertyKind::ObjectProperty(p) => {
                let key_span = (p.span.start, p.span.end);
                let name = if p.computed {
                    None
                } else {
                    crate::property_key::literal_property_name(cx, &p.key)
                };
                // §B.3.1 __proto__ Property Names in Object Initializers —
                // a non-shorthand `__proto__: value` sets the
                // [[Prototype]] directly when the value is an Object
                // or null, and is otherwise ignored. Shorthand and
                // computed forms stay ordinary definitions.
                if name.as_deref() == Some("__proto__")
                    && !p.shorthand
                    && !p.method
                    && p.kind == PropertyKind::Init
                {
                    if std::mem::replace(&mut seen_proto, true) {
                        return Err(CompileError::Syntax {
                            messages: vec![
                                "SyntaxError: duplicate __proto__ property in object literal"
                                    .to_string(),
                            ],
                            diagnostics: vec![crate::SyntaxDiagnostic {
                                code: "DUPLICATE_PROTO".to_string(),
                                message:
                                    "SyntaxError: duplicate __proto__ property in object literal"
                                        .to_string(),
                                range: Some((p.span.start, p.span.end)),
                                help: None,
                            }],
                        });
                    }
                    let value_reg = compile_expr(cx, &p.value, key_span)?;
                    let skip = (!matches!(p.value, Expression::NullLiteral(_)))
                        .then(|| super::branch_if_non_object(cx, value_reg, true, key_span));
                    cx.emit(
                        Op::SetPrototype,
                        [Operand::Register(dst), Operand::Register(value_reg)],
                        key_span,
                    );
                    if let Some(exits) = skip {
                        for exit in exits {
                            cx.patch_branch_to_here(exit);
                        }
                    }
                    continue;
                }
                let key =
                    crate::property_key::emit_property_key(cx, &p.key, name.as_deref(), key_span)?;
                // The context is created once per object. Only the closure
                // being defined can see it, including its parameter list.
                let method = p.method || p.kind != PropertyKind::Init;
                let attach_home = method && home.is_some();
                if attach_home {
                    cx.scopes.push(home.take().expect("object home"));
                }
                let value = compile_property_value(
                    cx,
                    p,
                    name.as_deref(),
                    super::ResultUse::Value(None),
                    key_span,
                );
                if attach_home {
                    home = cx.scopes.pop();
                }
                let value = value?;
                if p.kind == PropertyKind::Init {
                    if name.is_none() && expression_is_anonymous_function(&p.value) {
                        crate::property_key::emit_function_name(cx, value, key, "", key_span);
                    }
                    // A computed __proto__ defines an own data property too.
                    cx.emit(
                        Op::DefineDataProperty,
                        [
                            Operand::Register(dst),
                            Operand::Register(key),
                            Operand::Register(value),
                        ],
                        key_span,
                    );
                } else {
                    let (kind, prefix) = match p.kind {
                        PropertyKind::Get => (otter_bytecode::MemberKind::Getter, "get"),
                        PropertyKind::Set => (otter_bytecode::MemberKind::Setter, "set"),
                        PropertyKind::Init => unreachable!(),
                    };
                    crate::property_key::emit_function_name(cx, value, key, prefix, key_span);
                    emit_define_member(
                        cx,
                        dst,
                        key,
                        value,
                        otter_bytecode::MemberDefinition {
                            kind,
                            enumerable: true,
                            read_only: false,
                        },
                        key_span,
                    );
                }
            }
            // §13.2.5.5 PropertyDefinitionEvaluation —
            // `{ ...source }` copies enumerable own
            // properties from `source` onto the object
            // under construction via §7.3.31 CopyDataProperties.
            ObjectPropertyKind::SpreadProperty(s) => {
                let s_span = (s.span.start, s.span.end);
                let src = compile_expr(cx, &s.argument, s_span)?;
                cx.emit_copy_data_properties(dst, src, None, s_span);
            }
        }
    }
    cx.reset_scratch(mark);
    Ok(dst)
}

/// Largest static property prefix lowered to one `Op::NewObjectLiteral`.
const STATIC_OBJECT_LITERAL_MAX_KEYS: usize = 64;

/// The shape encoding needs distinct non-index names. Stop before the
/// first observable key or special definition and keep its evaluation in
/// the ordinary property loop.
fn static_key<'a>(
    module: &ModuleBuilder,
    p: &'a oxc_ast::ast::ObjectProperty<'_>,
) -> Option<&'a str> {
    if p.computed || p.kind != PropertyKind::Init {
        return None;
    }
    let key = match &p.key {
        PropertyKey::StaticIdentifier(id) => id.name.as_str(),
        PropertyKey::StringLiteral(lit) => module.literal_name(lit)?,
        _ => return None,
    };
    if key == "__proto__"
        || key
            .parse::<u32>()
            .is_ok_and(|index| index != u32::MAX && index.to_string() == key)
    {
        return None;
    }
    Some(key)
}

/// `true` when `expr` is an AnonymousFunctionDefinition per
/// §13.2.5.5 — an unnamed function / generator / async function
/// expression, an arrow, or an unnamed class expression (possibly
/// parenthesized).
pub(crate) fn expression_is_anonymous_function(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::ParenthesizedExpression(p) => expression_is_anonymous_function(&p.expression),
        Expression::FunctionExpression(f) => f.id.is_none(),
        Expression::ArrowFunctionExpression(_) => true,
        Expression::ClassExpression(c) => c.id.is_none(),
        _ => false,
    }
}

/// One method and named-evaluation path for both object literal encodings.
fn compile_property_value(
    cx: &mut Compiler,
    p: &oxc_ast::ast::ObjectProperty<'_>,
    name: Option<&str>,
    usage: super::ResultUse,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    use otter_bytecode::LazyMethodKind;
    if (p.method || p.kind != PropertyKind::Init)
        && let Expression::FunctionExpression(function) = &p.value
    {
        let kind = match p.kind {
            PropertyKind::Get => {
                if function.params.rest.is_some() {
                    return Err(CompileError::Syntax {
                        messages: vec![
                            "SyntaxError: a 'get' accessor must not have any formal parameters"
                                .to_string(),
                        ],
                        diagnostics: Vec::new(),
                    });
                }
                LazyMethodKind::Getter
            }
            PropertyKind::Set => LazyMethodKind::Setter,
            PropertyKind::Init => LazyMethodKind::Method,
        };
        let method_name = name
            .filter(|_| p.kind == PropertyKind::Init)
            .unwrap_or("<anonymous>");
        let record = compile_function(
            cx,
            method_name,
            function,
            FunctionKind::Method {
                home: otter_bytecode::SuperBinding::Instance,
                form: otter_bytecode::LazyForm::ObjectMethod(kind),
                definition: span,
            },
        )?;
        let dst = usage.destination().unwrap_or_else(|| cx.alloc_scratch());
        emit_make_callable(cx, dst, &record, (function.span.start, function.span.end));
        return Ok(dst);
    }
    let inferred = name.filter(|_| p.kind == PropertyKind::Init);
    Ok(super::lower_expression(cx, &p.value, inferred, usage, span)?.reg)
}
