//! Source-ordered extraction for declarations, parameters and assignments.
//!
//! # Contents
//! - [Pattern] borrows one source leaf or nested pattern and its default.
//! - [Input] describes the operation that supplies the next value.
//! - [array] and [object] emit one traversal for both Oxc pattern families.
//!
//! # Invariants
//! - Computed keys precede target evaluation. A reference is selected before
//!   the getter, iterator step or rest copy, and survives the default.
//! - Nested targets start after extraction. Initialization never resolves a
//!   dynamic environment. Assignment and var use the selected reference.
//! - Each sibling releases its temporaries. Only the source, iterator record
//!   and keys needed by an object rest outlive the current element.
//!
//! # See also
//! - [crate::assignment] for reference preparation and PutValue.
//! - [crate::control] for abrupt completion and iterator cleanup.

use crate::control::IteratorExit;
use crate::identifier_reference::{IdentifierReference, IdentifierUse};
use crate::value_list::{ValueList, emit_array};
use crate::*;
use oxc_ast::ast::{
    AssignmentTargetMaybeDefault, AssignmentTargetProperty, BindingPattern, PropertyKey,
};
use oxc_span::GetSpan;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindingMode {
    Var,
    Initialize,
}

impl BindingMode {
    pub(crate) fn declaration(kind: oxc_ast::ast::VariableDeclarationKind) -> Self {
        if kind.is_var() {
            Self::Var
        } else {
            Self::Initialize
        }
    }
}

/// A borrowed AST node. Nested elements are decoded only as they are emitted.
enum Target<'r, 'a> {
    Binding(&'r BindingPattern<'a>, BindingMode),
    Assignment(&'r AssignmentTarget<'a>),
    Shorthand(&'r str),
}

pub(crate) struct Pattern<'r, 'a> {
    target: Target<'r, 'a>,
    default: Option<&'r Expression<'a>>,
}

enum Input<'r, 'a> {
    Value(u16),
    Initializer(Option<&'r Expression<'a>>),
    Property(u16, MemberKey),
    CopyRest(u16, Option<u16>),
    Step(u16, u16),
    Drain(u16, u16),
}

impl Input<'_, '_> {
    fn read(
        self,
        cx: &mut Compiler,
        name: Option<&str>,
        destination: Option<u16>,
        span: (u32, u32),
    ) -> Result<u16, CompileError> {
        let dst = |cx: &mut Compiler| destination.unwrap_or_else(|| cx.alloc_scratch());
        Ok(match self {
            Self::Value(value) => value,
            Self::Initializer(Some(expr)) => {
                crate::expr::compile_expr_to(cx, expr, name, destination, span)?
            }
            Self::Initializer(None) => {
                let value = dst(cx);
                cx.emit(Op::LoadUndefined, [Operand::Register(value)], span);
                value
            }
            Self::Property(source, key) => {
                let value = dst(cx);
                MemberReference::Public(source, key).load(cx, value, span);
                value
            }
            Self::CopyRest(source, excluded) => {
                let value = dst(cx);
                cx.emit(Op::NewObject, [Operand::Register(value)], span);
                cx.emit_copy_data_properties(value, source, excluded, span);
                value
            }
            Self::Step(iterator, done) => {
                let value = dst(cx);
                cx.emit_iterator_next(iterator, value, done, span);
                value
            }
            Self::Drain(iterator, done) => {
                let array = emit_array(cx, &Default::default(), span);
                let value = cx.alloc_scratch();
                let start = cx.next_pc();
                cx.emit_iterator_next(iterator, value, done, span);
                let exit = cx.emit_branch_placeholder(Op::JumpIfTrue, Some(done), span);
                cx.emit(
                    Op::ArrayPush,
                    [Operand::Register(array), Operand::Register(value)],
                    span,
                );
                let back = cx.emit_branch_placeholder(Op::Jump, None, span);
                cx.patch_branch(back, start);
                cx.patch_branch_to_here(exit);
                array
            }
        })
    }
}

impl<'r, 'a> Pattern<'r, 'a> {
    pub(crate) fn binding(pattern: &'r BindingPattern<'a>, mode: BindingMode) -> Self {
        match pattern {
            BindingPattern::AssignmentPattern(d) => Self {
                target: Target::Binding(&d.left, mode),
                default: Some(&d.right),
            },
            _ => Self {
                target: Target::Binding(pattern, mode),
                default: None,
            },
        }
    }

    pub(crate) fn assignment(target: &'r AssignmentTarget<'a>) -> Self {
        Self {
            target: Target::Assignment(target),
            default: None,
        }
    }

    fn assignment_element(element: &'r AssignmentTargetMaybeDefault<'a>) -> Self {
        match element {
            AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => Self {
                target: Target::Assignment(&d.binding),
                default: Some(&d.init),
            },
            _ => Self::assignment(element.as_assignment_target().expect("assignment element")),
        }
    }

    pub(crate) fn bind_value(
        self,
        cx: &mut Compiler,
        value: u16,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        self.emit(cx, Input::Value(value), span)
    }

    pub(crate) fn parameter(
        mut self,
        cx: &mut Compiler,
        ordinal: u16,
        default: Option<&'r Expression<'a>>,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        self.default = default.or(self.default);
        self.bind_value(cx, ordinal, span)
    }

    pub(crate) fn initialize(
        self,
        cx: &mut Compiler,
        init: Option<&'r Expression<'a>>,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        self.emit(cx, Input::Initializer(init), span)
    }

    fn emit(
        self,
        cx: &mut Compiler,
        input: Input<'_, '_>,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        let mark = cx.scratch;
        let initializer = matches!(input, Input::Initializer(_));
        let read = |cx: &mut Compiler, name: Option<&str>, destination: Option<u16>| {
            let value = input.read(cx, name, destination, span)?;
            if let Some(init) = self.default {
                apply_default(cx, value, init, name)?;
            }
            Ok::<_, CompileError>(value)
        };
        let reference = match self.target {
            Target::Binding(BindingPattern::BindingIdentifier(id), BindingMode::Initialize) => {
                let name = id.name.as_str();
                let binding = cx.lookup_in_current_scope(name);
                let destination = match binding.map(|info| info.storage) {
                    Some(BindingStorage::Register { reg }) => Some(reg),
                    _ => None,
                };
                let value = read(cx, Some(name), destination)?;
                cx.initialize_declaration(name, binding, value, span)?;
                cx.reset_scratch(mark);
                return Ok(());
            }
            Target::Binding(BindingPattern::BindingIdentifier(id), BindingMode::Var) => {
                PreparedAssignmentTarget::Identifier(IdentifierReference::prepare(
                    cx,
                    id.name.as_str(),
                    IdentifierUse::Var,
                    span,
                )?)
            }
            Target::Shorthand(name) => PreparedAssignmentTarget::Identifier(
                IdentifierReference::prepare(cx, name, IdentifierUse::Assignment, span)?,
            ),
            Target::Assignment(target) if target.is_simple_assignment_target() => {
                prepare_simple_target(
                    cx,
                    target.to_simple_assignment_target(),
                    IdentifierUse::Assignment,
                    None,
                    span,
                )?
            }
            nested => {
                let source = read(cx, None, None)?;
                nested.destructure(cx, source, span)?;
                cx.reset_scratch(mark);
                return Ok(());
            }
        };
        let (name, destination) = match &reference {
            PreparedAssignmentTarget::Identifier(id) => {
                // A var initializer may need the previous value until its
                // last instruction. An assignment always finishes extraction
                // and the default before writing its selected destination.
                let dst = if initializer
                    && !cx.in_protected_range()
                    && !cx.capture.references_in_range(id.name, span)
                {
                    id.register(cx)
                } else {
                    None
                };
                (Some(id.name), dst)
            }
            PreparedAssignmentTarget::Member(_) => (None, None),
        };
        let value = read(cx, name, destination)?;
        assign_prepared_target(cx, reference, value, span);
        cx.reset_scratch(mark);
        Ok(())
    }
}

impl Target<'_, '_> {
    fn destructure(
        self,
        cx: &mut Compiler,
        src: u16,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        match self {
            Self::Binding(BindingPattern::ArrayPattern(p), mode) => array(
                cx,
                src,
                p.elements
                    .iter()
                    .map(|el| el.as_ref().map(|el| Pattern::binding(el, mode))),
                p.rest.as_ref().map(|r| Pattern::binding(&r.argument, mode)),
                span,
            ),
            Self::Assignment(AssignmentTarget::ArrayAssignmentTarget(p)) => array(
                cx,
                src,
                p.elements
                    .iter()
                    .map(|el| el.as_ref().map(Pattern::assignment_element)),
                p.rest.as_ref().map(|r| Pattern::assignment(&r.target)),
                span,
            ),
            Self::Binding(BindingPattern::ObjectPattern(p), mode) => object(
                cx,
                src,
                p.properties.iter().map(|prop| {
                    Property::Key(
                        &prop.key,
                        prop.computed,
                        Pattern::binding(&prop.value, mode),
                    )
                }),
                p.rest.as_ref().map(|r| Pattern::binding(&r.argument, mode)),
                span,
            ),
            Self::Assignment(AssignmentTarget::ObjectAssignmentTarget(p)) => object(
                cx,
                src,
                p.properties.iter().map(|prop| match prop {
                    AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                        Property::Shorthand(
                            p.binding.name.as_str(),
                            p.init.as_ref(),
                            (p.span.start, p.span.end),
                        )
                    }
                    AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                        Property::Key(&p.name, p.computed, Pattern::assignment_element(&p.binding))
                    }
                }),
                p.rest.as_ref().map(|r| Pattern::assignment(&r.target)),
                span,
            ),
            _ => unreachable!("leaf handled at reference selection"),
        }
    }
}

fn apply_default(
    cx: &mut Compiler,
    value: u16,
    init: &Expression<'_>,
    name: Option<&str>,
) -> Result<(), CompileError> {
    let span = (init.span().start, init.span().end);
    let mark = cx.scratch;
    let test = cx.alloc_scratch();
    cx.emit(Op::LoadUndefined, [Operand::Register(test)], span);
    cx.emit(
        Op::Equal,
        [
            Operand::Register(test),
            Operand::Register(value),
            Operand::Register(test),
        ],
        span,
    );
    let skip = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(test), span);
    cx.reset_scratch(mark);
    crate::expr::compile_expr_to(cx, init, name, Some(value), span)?;
    cx.patch_branch_to_here(skip);
    Ok(())
}

fn array<'r, 'a: 'r>(
    cx: &mut Compiler,
    source: u16,
    elements: impl ExactSizeIterator<Item = Option<Pattern<'r, 'a>>>,
    rest: Option<Pattern<'r, 'a>>,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let iterator = cx.open_iterator(source, false, span);
    if elements.len() == 0 && rest.is_none() {
        cx.emit_iterator_close(iterator, otter_bytecode::IteratorCloseMode::Normal, span);
        return Ok(());
    }
    let done = cx.alloc_scratch();
    cx.enter_iterator_scope(iterator, false);
    let start = cx.next_pc();
    for item in elements {
        if let Some(item) = item {
            item.emit(cx, Input::Step(iterator, done), span)?;
        } else {
            // IteratorStep only. The result object's value getter must not run.
            cx.emit_iterator_next(iterator, done, done, span);
        }
    }
    let drained = rest.is_some();
    if let Some(rest) = rest {
        rest.emit(cx, Input::Drain(iterator, done), span)?;
    }
    cx.finish_iterator_scope(
        start,
        IteratorExit::Pattern {
            done: (!drained).then_some(done),
        },
        span,
    );
    Ok(())
}

enum Property<'r, 'a> {
    Key(&'r PropertyKey<'a>, bool, Pattern<'r, 'a>),
    Shorthand(&'r str, Option<&'r Expression<'a>>, (u32, u32)),
}

fn object<'r, 'a: 'r>(
    cx: &mut Compiler,
    src: u16,
    properties: impl ExactSizeIterator<Item = Property<'r, 'a>>,
    rest: Option<Pattern<'r, 'a>>,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let null = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(src), span);
    let body = cx.emit_branch_placeholder(Op::Jump, None, span);
    cx.patch_branch_to_here(null);
    cx.emit_throw_error(
        otter_bytecode::ErrorKind::TypeError,
        "Cannot destructure null or undefined",
        span,
    );
    cx.patch_branch_to_here(body);

    let count = properties.len();
    let mut keys = (rest.is_some() && count > 1).then(|| ValueList::new(cx, count, span));
    let mut single = None;
    for property in properties {
        let mark = cx.scratch;
        let (key, element, span) = match property {
            Property::Key(key, computed, element) => {
                let span = (key.span().start, key.span().end);
                (MemberKey::prepare(cx, key, computed, span)?, element, span)
            }
            Property::Shorthand(name, default, span) => (
                MemberKey::Named(cx.intern_string_constant(name)),
                Pattern {
                    target: Target::Shorthand(name),
                    default,
                },
                span,
            ),
        };
        element.emit(cx, Input::Property(src, key), span)?;
        if let Some(keys) = &mut keys {
            let register = key.into_register(cx, span);
            keys.push(cx, register, span);
        } else if rest.is_some() {
            single = Some(key.into_register(cx, span));
        } else {
            cx.reset_scratch(mark);
        }
    }
    if let Some(rest) = rest {
        let excluded = keys.map(|keys| keys.materialize(cx, span)).or(single);
        rest.emit(cx, Input::CopyRest(src, excluded), span)?;
    }
    Ok(())
}
