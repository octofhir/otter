//! Class declaration and expression lowering helpers.
//!
//! # Contents
//! - [`compile_class`] - lower class declarations and expressions into bytecode.
//! - [`is_top_level_super_call`] - detect constructor-level `super(...)` calls.
//! - [`load_synthetic_capture`] - resolve synthetic class capture bindings.
//! - [`constructor`] - constructor and instance-field lowering helpers.
//! - [`static_block`] - static field and block lowering.
//! - [`super_ops`] - `super` call and member lowering.
//! - [`load_private_key`] resolves private keys and their declaring brand.
//!
//! # Invariants
//! - Heritage and keys use the enclosing home. Each method consumes its
//!   key immediately. Static field keys stay in registers until initialization.
//!   Instance keys escape into the constructor's class context.
//! - Capture analysis validates private names and super permissions.
//! - Lexical slots own private names and brands for eager, eval and lazy code.
//! - Each class evaluation gets fresh lexical bindings. A nested home
//!   must stay out of the context captured by heritage and keys. The
//!   class scope supplies the bindings that methods, constructors and static
//!   blocks reach: private names (`#name`), the private brand, the home
//!   objects, the inner class name, and pre-evaluated
//!   computed instance keys. Their names are not identifiers, so no source
//!   binding collides with them, and resolution by name follows the
//!   PrivateEnvironment / HomeObject nesting.
//!
//! # See also
//! - `functions` and `scope`

mod constructor;
mod static_block;
mod super_ops;

pub(crate) use constructor::*;
use static_block::{StaticInitializer, emit_static_initializer};
pub(crate) use super_ops::*;

use crate::*;
use otter_bytecode::{MemberDefinition, MemberKind};
use oxc_ast::ast::{ClassElement, MethodDefinitionKind, PropertyKey};

/// Lower a class in source order. Prepare private names, install methods
/// on the prototype and statics, and compile the constructor with the
/// collected instance initializers. Static initialization follows MakeClass.
pub(crate) fn compile_class(
    cx: &mut Compiler,
    class: &oxc_ast::ast::Class<'_>,
    class_name: Option<&str>,
) -> Result<u16, CompileError> {
    let span = (class.span.start, class.span.end);

    // Reject features explicitly out of scope for the foundation
    // slice. Surface clear diagnostics so callers can tell what's
    // not supported yet.
    if !class.decorators.is_empty() {
        return Err(CompileError::Unsupported {
            node: "ClassDeclaration: decorators".to_string(),
            span,
        });
    }
    if class.r#abstract {
        return Err(CompileError::Unsupported {
            node: "ClassDeclaration: abstract".to_string(),
            span,
        });
    }
    if class.declare {
        // Pure type-level declaration — emit nothing observable
        // and hand the caller a `Value::Undefined` register.
        let dst = cx.alloc_scratch();
        cx.emit(Op::LoadUndefined, [Operand::Register(dst)], span);
        return Ok(dst);
    }

    // §15.7.1 — ALL parts of a class definition are strict mode
    // code: the heritage expression, computed keys, and the inline
    // static-element evaluation lowered into this frame.
    let saved_strict = cx.is_strict;
    cx.is_strict = true;
    cx.enter_scope(otter_bytecode::ScopeKind::Class);
    // §15.7.1 — while heritage / computed keys lower inline into a
    // sloppy frame, property stores must carry strict PutValue
    // failure semantics (the frame's own function stays sloppy).
    let saved_class_parts = cx.strict_class_parts;
    cx.strict_class_parts = saved_class_parts || !saved_strict;
    let result = compile_class_strict(cx, class, class_name, span);
    cx.top_mut().is_strict = saved_strict;
    cx.top_mut().strict_class_parts = saved_class_parts;
    result
}

/// Declare one class-scope slot. Each class evaluation creates the scope's
/// context afresh, so a class expression evaluated in a loop gets distinct
/// bindings per evaluation.
fn declare_class_slot(
    cx: &mut Compiler,
    name: &str,
    kind: otter_bytecode::SlotKind,
    span: (u32, u32),
) -> Result<crate::scope::BindingStorage, CompileError> {
    cx.declare_forced_slot(name, kind, span)
}

fn compile_class_strict(
    cx: &mut Compiler,
    class: &oxc_ast::ast::Class<'_>,
    class_name: Option<&str>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    // §15.7.14 step 4 — the class scope gets an immutable binding
    // for the class name before the heritage evaluates: `extends`
    // reads / writes hit the TDZ, body code (methods, field and
    // static initializers) sees the final class value, and writes
    // throw TypeError (class bodies are strict).
    // §15.7.14 — only a source-level BindingIdentifier creates the
    // classBinding; a NamedEvaluation inferred name sets the `name`
    // property but binds nothing (`let C = class { static f = C }`
    // still reads the OUTER `C`, hitting its TDZ).
    let class_binding = if let Some(name) = class_name.filter(|_| class.id.is_some()) {
        let storage = declare_class_slot(cx, name, otter_bytecode::SlotKind::Class, span)?;
        cx.mark_fn_self_name(name);
        Some((name, storage))
    } else {
        None
    };

    // Evaluate the parent class first so observable side-effects
    // happen exactly once per declaration, in source order.
    let super_reg = match class.heritage.as_ref().map(|heritage| &heritage.expression) {
        Some(expr) => {
            let r = compile_expr(cx, expr, span)?;
            // §15.7.14 step 6.f — the heritage must be null or a
            // constructor; arrows / generators / async functions /
            // non-callables throw TypeError before prototype reads.
            cx.emit(
                Op::ClassCheck,
                [Operand::Imm32(0), Operand::Register(r)],
                span,
            );
            Some(r)
        }
        None => None,
    };

    // Heritage sees the enclosing private environment. Declare this class's
    // keys only now, before evaluating any computed name in its body.
    use otter_bytecode::SlotKind;
    let mut has_outer_expression = super_reg.is_some();
    let mut ctor_method = None;
    let mut needs_brand = false;
    for element in &class.body.body {
        let (key, kind) = match element {
            ClassElement::MethodDefinition(m) => {
                if m.kind == MethodDefinitionKind::Constructor {
                    if ctor_method.replace(&**m).is_some() {
                        return Err(CompileError::Unsupported {
                            node: "ClassDeclaration: multiple constructors".to_string(),
                            span: (m.span.start, m.span.end),
                        });
                    }
                    continue;
                }
                has_outer_expression |= m.computed;
                (
                    &m.key,
                    if m.r#static {
                        SlotKind::PrivateName
                    } else {
                        SlotKind::PrivateMethod
                    },
                )
            }
            ClassElement::PropertyDefinition(p) if !p.declare => {
                let pspan = (p.span.start, p.span.end);
                if !p.decorators.is_empty() {
                    return Err(CompileError::Unsupported {
                        node: "ClassDeclaration: decorated field".to_string(),
                        span: pspan,
                    });
                }
                has_outer_expression |= p.computed;
                (&p.key, SlotKind::PrivateName)
            }
            ClassElement::AccessorProperty(a) => (&a.key, SlotKind::PrivateName),
            _ => continue,
        };
        let PropertyKey::PrivateIdentifier(id) = key else {
            continue;
        };
        let name = id.name.as_str();
        let binding = private_name_binding(name);
        // The early-error walk already rejected duplicates other than a
        // getter/setter pair. Both halves use the same runtime key.
        if cx
            .scopes
            .last()
            .expect("class scope")
            .bindings
            .contains_key(&binding)
        {
            continue;
        }
        needs_brand |= kind == SlotKind::PrivateMethod;
        let scratch_mark = cx.scratch;
        let storage = declare_class_slot(cx, &binding, kind, span)?;
        let key_reg = emit_private_symbol_key(cx, name, span)?;
        cx.emit_store_storage(key_reg, storage, span);
        cx.mark_initialized(&binding);
        cx.reset_scratch(scratch_mark);
    }

    if needs_brand {
        let storage = declare_class_slot(
            cx,
            PRIVATE_BRAND_BINDING,
            otter_bytecode::SlotKind::PrivateBrand,
            span,
        )?;
        let mark = cx.scratch;
        let key_reg = emit_private_symbol_key(cx, "brand", span)?;
        cx.emit_store_storage(key_reg, storage, span);
        cx.mark_initialized(PRIVATE_BRAND_BINDING);
        cx.reset_scratch(mark);
    }

    // Build the prototype object up-front so methods can be
    // installed on it as we walk the class body. For `extends`,
    // chain `C.prototype` from the parent's prototype. Statics
    // object — own static methods live here and chain to the
    // parent's statics for `extends`.
    let prototype_reg = cx.alloc_scratch();
    cx.emit(Op::NewObject, [Operand::Register(prototype_reg)], span);
    let statics_reg = cx.alloc_scratch();
    cx.emit(Op::NewObject, [Operand::Register(statics_reg)], span);
    if let Some(parent_reg) = super_reg {
        let mark = cx.scratch;
        // §15.7.14 ClassDefinitionEvaluation step 6 — `extends null`
        // (or any superclass value that is null) gives protoParent =
        // null: `C.prototype.[[Prototype]]` is null and the parent's
        // `prototype` slot is never read. Branch on the runtime value
        // so a literal `extends null` and a dynamic null both work.
        let to_null = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(parent_reg), span);
        let parent_proto = cx.alloc_scratch();
        cx.emit_load_property(parent_proto, parent_reg, "prototype", span);
        cx.emit(
            Op::SetPrototype,
            [
                Operand::Register(prototype_reg),
                Operand::Register(parent_proto),
            ],
            span,
        );
        cx.emit(
            Op::SetPrototype,
            [
                Operand::Register(statics_reg),
                Operand::Register(parent_reg),
            ],
            span,
        );
        let done = cx.emit_branch_placeholder(Op::Jump, None, span);
        cx.patch_branch_to_here(to_null);
        let null_reg = cx.alloc_scratch();
        cx.emit(
            Op::LoadPrimitive,
            otter_bytecode::PrimitiveLiteral::Null.operands(null_reg),
            span,
        );
        cx.emit(
            Op::SetPrototype,
            [
                Operand::Register(prototype_reg),
                Operand::Register(null_reg),
            ],
            span,
        );
        cx.patch_branch_to_here(done);
        cx.reset_scratch(mark);
    }

    let brand = needs_brand.then(|| cx.innermost_location());
    // Direct eval and lazy arrows see the complete descriptor, even slots
    // appended after their creation. Keep the new home out of their chain
    // when a heritage expression or key can refer to an enclosing method.
    let separate_home = has_outer_expression && cx.super_binding.allows_property();
    if separate_home {
        cx.enter_scope(otter_bytecode::ScopeKind::ObjectHome);
    }
    let home = declare_class_slot(cx, SUPER_HOME_NAME, SlotKind::SuperHome, span)?;
    cx.emit_store_storage(prototype_reg, home, span);
    cx.mark_initialized(SUPER_HOME_NAME);
    let class_self_storage = declare_class_slot(cx, CLASS_SELF_NAME, SlotKind::ClassSelf, span)?;

    // §15.7.14 step 17 — `proto.constructor` is created BEFORE the
    // class elements run, so among the prototype's string keys it
    // precedes the methods (OrdinaryOwnPropertyKeys lists string keys
    // in insertion order; integer-index keys still sort ahead of
    // both). Reserve the slot now with a placeholder value; `MakeClass`
    // overwrites it with the real class constructor. Mirrors the method
    // path's non-enumerable, writable, configurable data descriptor.
    {
        let mark = cx.scratch;
        let undef_reg = cx.alloc_scratch();
        cx.emit(Op::LoadUndefined, [Operand::Register(undef_reg)], span);
        let key_reg = cx.alloc_scratch();
        let ctor_key_const = cx.intern_string_constant("constructor");
        cx.emit(
            Op::LoadString,
            [
                Operand::Register(key_reg),
                Operand::ConstIndex(ctor_key_const),
            ],
            span,
        );
        emit_define_member(
            cx,
            prototype_reg,
            key_reg,
            undef_reg,
            MemberDefinition {
                kind: MemberKind::Value,
                enumerable: false,
                read_only: false,
            },
            span,
        );
        cx.reset_scratch(mark);
    }

    // §15.7.14. Only static fields and blocks must wait for MakeClass.
    // Define each method as soon as its key has been evaluated.
    enum PendingStatic<'r, 'a> {
        Field(&'r oxc_ast::ast::PropertyDefinition<'a>, Option<u16>),
        Block(&'r oxc_ast::ast::StaticBlock<'a>),
    }
    let mut statics = Vec::new();
    let mut instance_fields = Vec::new();
    let mut fields_contain_eval = false;
    for element in &class.body.body {
        match element {
            ClassElement::MethodDefinition(m) if m.kind != MethodDefinitionKind::Constructor => {
                let mark = cx.scratch;
                let key = m
                    .computed
                    .then(|| emit_computed_key(cx, &m.key, m.r#static, (m.span.start, m.span.end)))
                    .transpose()?;
                let target = if m.r#static {
                    statics_reg
                } else {
                    prototype_reg
                };
                emit_method(cx, m, target, key)?;
                cx.reset_scratch(mark);
            }
            ClassElement::PropertyDefinition(p) if !p.declare => {
                let pspan = (p.span.start, p.span.end);
                if p.r#static {
                    let key = p
                        .computed
                        .then(|| emit_computed_key(cx, &p.key, true, pspan))
                        .transpose()?;
                    statics.push(PendingStatic::Field(p, key));
                    continue;
                }
                if p.computed {
                    let binding = field_key_binding_name(instance_fields.len());
                    let storage = declare_class_slot(cx, &binding, SlotKind::Synthetic, pspan)?;
                    let mark = cx.scratch;
                    let key = emit_computed_key(cx, &p.key, false, pspan)?;
                    cx.emit_store_storage(key, storage, pspan);
                    cx.mark_initialized(&binding);
                    cx.reset_scratch(mark);
                }
                fields_contain_eval |= p
                    .value
                    .as_ref()
                    .is_some_and(|expr| cx.capture.initializer_contains_eval(expr));
                instance_fields.push(&**p);
            }
            ClassElement::StaticBlock(block) => statics.push(PendingStatic::Block(block)),
            _ => {}
        }
    }

    // Compile the constructor body. When the user didn't write one,
    // synthesize the spec defaults: a base class gets an empty body,
    // a derived class gets `constructor(...args) { super(...args); }`.
    let display_name = class_name.unwrap_or("<class>").to_string();

    let injection = FieldInjection {
        fields: &instance_fields,
        contains_eval: fields_contain_eval,
        is_derived: super_reg.is_some(),
        brand,
    };
    let ctor_record = match ctor_method {
        Some(m) => compile_class_constructor(cx, &display_name, m, injection)?,
        None => compile_synthetic_constructor(cx, &display_name, span, injection)?,
    };

    // Give the class name a runtime identity that a `p: C` annotation can be
    // resolved against. A second class of the same name makes the name
    // ambiguous and drops every site that referenced it.
    let ctor_id = ctor_record.function_id;
    if let Some(class_name) = class_name {
        cx.class_hints.declare(class_name, ctor_id);
    }

    // §20.2.3.5 — a class's `toString` reports the entire class
    // definition, so the constructor's [[SourceText]] spans the whole
    // `class … {}` rather than just the (possibly synthesized)
    // constructor body.
    {
        let module = Rc::clone(&cx.top_mut().module);
        module
            .borrow_mut()
            .functions
            .get_mut(ctor_id as usize)
            .expect("compiled constructor slot")
            .source_text_span = Some(span);
    }

    let ctor_reg = cx.alloc_scratch();
    emit_make_callable(cx, ctor_reg, &ctor_record, span);

    // §15.7.14 steps 16/25 — the class value exists (and the class
    // scope binding initializes to it) *before* the static elements
    // run, so `static x = C.someStatic` and static blocks observe
    // the real class.
    let class_reg = cx.alloc_scratch();
    // Operand 4 — the parent class value (identity for the class's
    // [[GetPrototypeOf]]); undefined marks a base class.
    let parent_value_reg = match super_reg {
        Some(reg) => reg,
        None => {
            let r = cx.alloc_scratch();
            cx.emit(Op::LoadUndefined, [Operand::Register(r)], span);
            r
        }
    };
    cx.emit(
        Op::MakeClass,
        [
            Operand::Register(class_reg),
            Operand::Register(ctor_reg),
            Operand::Register(prototype_reg),
            Operand::Register(statics_reg),
            Operand::Register(parent_value_reg),
        ],
        span,
    );
    if let Some((name, storage)) = class_binding {
        cx.emit_store_storage(class_reg, storage, span);
        cx.mark_initialized(name);
    }
    cx.emit_store_storage(class_reg, class_self_storage, span);
    cx.mark_initialized(CLASS_SELF_NAME);

    for element in statics {
        let mark = cx.scratch;
        match element {
            PendingStatic::Field(p, computed) => {
                let pspan = (p.span.start, p.span.end);
                let (key_reg, inferred_name) = match computed {
                    Some(key) => (key, None),
                    None => emit_literal_key(cx, &p.key, pspan)?,
                };
                let value_reg = if let Some(expr) = &p.value {
                    emit_static_initializer(
                        cx,
                        &display_name,
                        class_reg,
                        StaticInitializer::Field(expr, inferred_name.as_deref()),
                        pspan,
                    )?
                } else {
                    let dst = cx.alloc_scratch();
                    cx.emit(Op::LoadUndefined, [Operand::Register(dst)], pspan);
                    dst
                };
                if matches!(p.key, PropertyKey::PrivateIdentifier(_)) {
                    MemberReference::Computed(statics_reg, key_reg).store(cx, value_reg, pspan);
                } else {
                    if inferred_name.is_none() {
                        name_field_initializer(cx, p, value_reg, key_reg, pspan);
                    }
                    emit_define_member(
                        cx,
                        statics_reg,
                        key_reg,
                        value_reg,
                        MemberDefinition::FIELD,
                        pspan,
                    );
                }
            }
            PendingStatic::Block(s) => {
                emit_static_initializer(
                    cx,
                    &display_name,
                    class_reg,
                    StaticInitializer::Block(&s.body),
                    (s.span.start, s.span.end),
                )?;
            }
        }
        cx.reset_scratch(mark);
    }

    if separate_home {
        cx.exit_scope();
    }
    cx.exit_scope();
    Ok(class_reg)
}

/// Canonicalize once, before naming a function or installing its descriptor.
fn emit_computed_key(
    cx: &mut Compiler,
    key: &PropertyKey<'_>,
    is_static: bool,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    // A nested class can shadow an enclosing method's home. Hide only
    // the class home while evaluating its key. Keep private names visible.
    let home = if cx
        .scopes
        .last()
        .is_some_and(|s| s.kind == otter_bytecode::ScopeKind::ObjectHome)
    {
        cx.scopes.pop()
    } else {
        None
    };
    let result = crate::synthetic::emit_property_key(cx, key, None, span);
    if let Some(scope) = home {
        cx.scopes.push(scope);
    }
    let dst = result?;
    if is_static {
        cx.emit(
            Op::ClassCheck,
            [Operand::Imm32(1), Operand::Register(dst)],
            span,
        );
    }
    Ok(dst)
}

/// Return the actual property key and, when known, its inferred name.
/// Private names use a symbol key with a separate '#name' display name.
fn emit_literal_key(
    cx: &mut Compiler,
    key: &PropertyKey<'_>,
    span: (u32, u32),
) -> Result<(u16, Option<String>), CompileError> {
    if let PropertyKey::PrivateIdentifier(pid) = key {
        let id = pid.name.as_str();
        return Ok((
            load_private_key(cx, None, id, span)?,
            Some(format!("#{id}")),
        ));
    }
    let name = crate::synthetic::literal_property_name(key);
    let reg = crate::synthetic::emit_property_key(cx, key, name.as_deref(), span)?;
    Ok((reg, name))
}

fn name_field_initializer(
    cx: &mut Compiler,
    field: &oxc_ast::ast::PropertyDefinition<'_>,
    value: u16,
    key: u16,
    span: (u32, u32),
) {
    if field
        .value
        .as_ref()
        .is_some_and(crate::expr::object_array::expression_is_anonymous_function)
    {
        crate::synthetic::emit_function_name(cx, value, key, "", span);
    }
}

fn emit_method(
    cx: &mut Compiler,
    m: &oxc_ast::ast::MethodDefinition<'_>,
    target: u16,
    computed: Option<u16>,
) -> Result<(), CompileError> {
    use otter_bytecode::LazyMethodKind;
    let method_span = (m.span.start, m.span.end);
    let (kind, lazy_kind, prefix) = match m.kind {
        MethodDefinitionKind::Get => {
            if m.value.params.rest.is_some() {
                return Err(CompileError::Syntax {
                    messages: vec![
                        "SyntaxError: a 'get' accessor must not have any formal parameters"
                            .to_string(),
                    ],
                    diagnostics: Vec::new(),
                });
            }
            (MemberKind::Getter, LazyMethodKind::Getter, "get")
        }
        MethodDefinitionKind::Set => (MemberKind::Setter, LazyMethodKind::Setter, "set"),
        MethodDefinitionKind::Method => (MemberKind::Value, LazyMethodKind::Method, ""),
        MethodDefinitionKind::Constructor => unreachable!("constructor compiled separately"),
    };
    let private = matches!(m.key, PropertyKey::PrivateIdentifier(_));
    let (key, name) = match computed {
        Some(reg) => (reg, None),
        None => emit_literal_key(cx, &m.key, method_span)?,
    };
    cx.next_method_home = if m.r#static {
        otter_bytecode::SuperBinding::Static
    } else {
        otter_bytecode::SuperBinding::Instance
    };
    cx.next_fn_lazy_method = Some((
        otter_bytecode::LazyForm::ClassMethod(lazy_kind),
        (m.value.span.start, m.value.span.end),
    ));
    // §20.2.3.5 — a method's [[SourceText]] is its `MethodDefinition`.
    // `method_span` matches that for an instance method; for a
    // static one it would also span the `static` ClassElement
    // prefix (which is not part of MethodDefinition), so those fall
    // back to the permitted NativeFunction form.
    if !m.r#static {
        cx.next_fn_source_text_span = Some(method_span);
    }
    let m_record = compile_function_full(
        cx,
        name.as_deref().unwrap_or("<computed>"),
        &m.value.params,
        &m.value.body,
        method_span,
        m.value.r#async,
        m.value.generator,
        true,
    )?;
    let m_reg = cx.alloc_scratch();
    emit_make_callable_object(cx, m_reg, &m_record, method_span);

    if !private && (name.is_none() || !prefix.is_empty()) {
        crate::synthetic::emit_function_name(cx, m_reg, key, prefix, method_span);
    }
    emit_define_member(
        cx,
        target,
        key,
        m_reg,
        MemberDefinition {
            kind,
            enumerable: false,
            // PrivateSet distinguishes a method from a field by this attribute.
            read_only: private && m.kind == MethodDefinitionKind::Method,
        },
        method_span,
    );
    Ok(())
}

/// for instance-field initialisers per §15.7.10 step 9.
pub(crate) fn is_top_level_super_call(stmt: &Statement<'_>) -> bool {
    let Statement::ExpressionStatement(es) = stmt else {
        return false;
    };
    let Expression::CallExpression(call) = &es.expression else {
        return false;
    };
    matches!(call.callee, Expression::Super(_))
}

/// `super(...), rest…` as an expression statement: the leading super call
/// and the expressions after it.
pub(crate) fn leading_super_call_in_sequence<'s, 'a>(
    stmt: &'s Statement<'a>,
) -> Option<(&'s Expression<'a>, &'s [Expression<'a>])> {
    let Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    let Expression::SequenceExpression(sequence) = &es.expression else {
        return None;
    };
    let (first, rest) = sequence.expressions.split_first()?;
    let Expression::CallExpression(call) = first else {
        return None;
    };
    matches!(call.callee, Expression::Super(_)).then_some((first, rest))
}

/// Class-scope slot holding the prototype object instance methods belong
/// to — their [[HomeObject]]; `super.x` walks one hop up its
/// `[[Prototype]]` chain.
pub(crate) const SUPER_HOME_NAME: &str = "%home";

/// The actual class constructor is the home of static members and the
/// source of the live parent constructor for `super()`.
pub(crate) const CLASS_SELF_NAME: &str = "%class";

/// Class-scope slot holding the private-methods brand symbol.
pub(crate) const PRIVATE_BRAND_BINDING: &str = "%brand";

/// Class-scope slot name of private name `#name`.
pub(crate) fn private_name_binding(name: &str) -> String {
    format!("#{name}")
}

/// Which home-object slot `super.x` resolves through in the current
/// context (statics side for static elements, prototype side
/// otherwise).
pub(crate) fn super_home_binding_name(cx: &Compiler) -> &'static str {
    if cx.super_binding == otter_bytecode::SuperBinding::Static {
        CLASS_SELF_NAME
    } else {
        SUPER_HOME_NAME
    }
}

/// Class-scope slot of the `idx`-th instance field's computed property
/// key, evaluated once at class-definition time per §15.7.14.
pub(crate) fn field_key_binding_name(idx: usize) -> String {
    format!("%fieldkey_{idx}")
}

/// Load a class-scope binding (`%home`, `%class`, …) resolved by name.
/// Returns [`CompileError::Unsupported`] when no enclosing class declares
/// it, which is what the user sees on stray `super` usages.
pub(crate) fn load_synthetic_capture(
    cx: &mut Compiler,
    name: &str,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    cx.load_internal(name, span)
        .ok_or_else(|| CompileError::Unsupported {
            node: format!("super used outside a class method (`{name}` not in scope)"),
            span,
        })
}

/// Resolve a private reference once. Only instance methods and accessors
/// require the receiver to carry the declaring class's own brand. Class
/// definitions and `#name in object` request just the key, without a receiver.
pub(crate) fn load_private_key(
    cx: &mut Compiler,
    receiver: Option<u16>,
    name: &str,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let binding = private_name_binding(name);
    let resolved = cx
        .resolve_name(&binding)
        .ok_or_else(|| CompileError::Unsupported {
            node: format!("private name `#{name}` missing runtime key binding"),
            span,
        })?;
    if let Some(receiver) = receiver
        && resolved.info.kind == otter_bytecode::SlotKind::PrivateMethod
    {
        let brand = cx
            .load_at(resolved.location, PRIVATE_BRAND_BINDING, span)
            .ok_or_else(|| CompileError::Unsupported {
                node: format!("missing class brand for private method `#{name}`"),
                span,
            })?;
        cx.emit(
            Op::PrivateBrandCheck,
            [Operand::Register(receiver), Operand::Register(brand)],
            span,
        );
    }
    let dst = cx.alloc_scratch();
    cx.emit_binding_load(dst, &binding, &resolved, span);
    Ok(dst)
}

fn emit_private_symbol_key(
    cx: &mut Compiler,
    name: &str,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    // §6.2.12 — a dedicated Private Name carrier (not a plain
    // `Symbol(...)` call): the runtime marker keeps private access
    // out of Proxy traps and arms the §7.3.28 extensibility check.
    let key_reg = cx.alloc_scratch();
    let desc = cx.intern_string_constant(&format!("#{name}"));
    cx.emit(
        Op::NewPrivateName,
        [Operand::Register(key_reg), Operand::ConstIndex(desc)],
        span,
    );
    Ok(key_reg)
}

/// Define `value` on `target` under the property key in `key` as the
/// data property, getter or setter `definition` names (§10.2.8
/// DefineMethodProperty, §15.4.5).
pub(crate) fn emit_define_member(
    cx: &mut Compiler,
    target: u16,
    key: u16,
    value: u16,
    definition: MemberDefinition,
    span: (u32, u32),
) {
    cx.emit(
        Op::DefineMember,
        [
            Operand::Register(target),
            Operand::Register(key),
            Operand::Register(value),
            Operand::Imm32(definition.to_imm32()),
        ],
        span,
    );
}
