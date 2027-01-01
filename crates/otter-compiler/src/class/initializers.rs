//! Class-scoped executable bodies and instance initialization.
//!
//! # Contents
//! - [compile_constructor] handles explicit and default constructor entry.
//! - [compile_class_body] builds strict bodies for fields, blocks and defaults.
//! - [initialize_instance] emits the initializer call on the bound receiver.
//!
//! # Invariants
//! - Class evaluation creates at most one instance initializer. It captures
//!   the class context and never sees intervening constructor locals.
//! - A base constructor initializes before binding parameters. A derived
//!   constructor initializes immediately after a successful BindThisValue,
//!   even when an arrow or direct eval performed the call.
//! - The initializer slot is addressed relative to the exact class binding.
//!   A class without fields or brand emits no initializer or call.
//!
//! # See also
//! - [crate::expr::construct] handles argument effects and super completion.
//! - [super::compile_class] retains computed keys and installs static values.

use super::environment::{
    CLASS_SELF_NAME, INSTANCE_INITIALIZER, PRIVATE_BRAND_BINDING, SUPER_HOME_NAME, class_binding,
    load_class_binding,
};
use crate::compiler::Resolved;
use crate::*;
use otter_bytecode::{MemberDefinition, MemberKind, SuperBinding};
use oxc_ast::ast::{MethodDefinition, PropertyDefinition, PropertyKey};

const PRIVATE_FIELD: MemberDefinition = MemberDefinition {
    kind: MemberKind::PrivateField,
    ..MemberDefinition::FIELD
};

pub(super) enum ClassBody<'r, 'a> {
    Default(ClassConstructor),
    Instance {
        fields: &'r [&'r PropertyDefinition<'a>],
        brand: bool,
        contains_eval: bool,
    },
    Block(&'r oxc_allocator::Vec<'a, Statement<'a>>),
    Field(&'r Expression<'a>, Option<&'r str>),
}

pub(super) fn compile_constructor(
    cx: &mut Compiler,
    name: &str,
    method: Option<&MethodDefinition<'_>>,
    kind: ClassConstructor,
    span: (u32, u32),
) -> Result<ClosureRecord, CompileError> {
    let Some(method) = method else {
        return compile_class_body(cx, name, ClassBody::Default(kind), span);
    };
    compile_function_impl(
        cx,
        FunctionSpec {
            name,
            params: &method.value.params,
            body: method.value.body.as_deref().map(crate::body::Body::Block),
            span: (method.span.start, method.span.end),
            is_async: false,
            is_generator: false,
            force_strict: true,
            is_arrow: false,
            nfe_self: false,
            constructor: Some(kind),
        },
    )
}

/// Generated functions have no source parameter list. The default derived
/// constructor forwards the actual arguments without invoking an iterator.
pub(super) fn compile_class_body(
    cx: &mut Compiler,
    name: &str,
    body: ClassBody<'_, '_>,
    span: (u32, u32),
) -> Result<ClosureRecord, CompileError> {
    let module = Rc::clone(&cx.module);
    let mut child = FunctionContext::new(Rc::clone(&module))
        .with_strict(true)
        .with_module_url(cx.module_url.clone());
    let default = matches!(body, ClassBody::Default(_));
    let derived = matches!(body, ClassBody::Default(ClassConstructor::Derived));
    child.new_target_allowed = true;
    child.in_field_initializer = !default;
    let (home, display) = match &body {
        ClassBody::Default(kind) => (kind.home(), name.to_owned()),
        ClassBody::Instance { contains_eval, .. } => {
            child.contains_direct_eval = *contains_eval;
            (SuperBinding::Instance, format!("{name}.<instance-init>"))
        }
        ClassBody::Block(statements) => {
            let facts = cx.capture.static_block(statements);
            child.captured_names = cx.capture.captured(facts, false);
            child.contains_direct_eval = cx.capture.contains_eval(facts);
            if child.contains_direct_eval {
                child
                    .captured_names
                    .extend(cx.capture.own_names(facts, false));
            }
            (SuperBinding::Static, format!("{name}.<static-init>"))
        }
        ClassBody::Field(expr, _) => {
            child.contains_direct_eval = cx.capture.initializer_contains_eval(expr);
            (SuperBinding::Static, format!("{name}.<static-field-init>"))
        }
    };
    child.super_binding = home;
    let ctx = cx.innermost_ctx();
    child.closure_context_empty = ctx == crate::scope::CtxReg::Closure && cx.closure_context_empty;
    cx.push(child);
    cx.enter_scope_with_flags(
        otter_bytecode::ScopeKind::Body,
        otter_bytecode::ScopeFlags {
            strict: true,
            var_scope: true,
            has_extension: false,
        },
    );
    let function_id = module.borrow_mut().push_function(Function {
        name: display.into(),
        span,
        is_strict: true,
        is_method: !default,
        has_rest: derived,
        is_derived_constructor: derived,
        module_url: cx.module_url.as_str().into(),
        ..Default::default()
    });
    let result = emit_body(cx, body, span);
    cx.exit_scope();
    let child = cx.pop();
    result?;
    let needs_context = cx.finish_body(child, function_id, "class body")?;
    Ok(ClosureRecord {
        function_id,
        ctx,
        needs_context,
        is_arrow: false,
    })
}

fn emit_body(
    cx: &mut Compiler,
    body: ClassBody<'_, '_>,
    span: (u32, u32),
) -> Result<(), CompileError> {
    match body {
        ClassBody::Default(ClassConstructor::Base) => initialize_base_instance(cx, span)?,
        ClassBody::Default(ClassConstructor::Derived) => {
            let dst = crate::expr::construct::compile_super_call(cx, None, span)?;
            cx.emit(Op::Return, [Operand::Register(dst)], span);
            return Ok(());
        }
        ClassBody::Instance { fields, brand, .. } => {
            emit_instance_elements(cx, fields, brand, span)?
        }
        ClassBody::Block(statements) => {
            let declarations = Declarations::body(statements);
            pre_declare_var_bindings(cx, &declarations.vars, span)?;
            pre_declare_lexical_bindings(cx, &declarations.lexicals, span)?;
            declarations.functions.instantiate(cx)?;
            for stmt in statements {
                compile_discarded_statement(cx, stmt)?;
            }
        }
        ClassBody::Field(expr, name) => {
            let value = crate::expr::compile_expr_to(cx, expr, name, None, span)?;
            cx.emit(Op::Return, [Operand::Register(value)], span);
            return Ok(());
        }
    }
    cx.emit(Op::ReturnUndefined, [], span);
    Ok(())
}

pub(super) fn emit_static_initializer(
    cx: &mut Compiler,
    name: &str,
    receiver: u16,
    body: ClassBody<'_, '_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let record = compile_class_body(cx, name, body, span)?;
    let callable = cx.alloc_scratch();
    emit_make_callable(cx, callable, &record, span);
    invoke(cx, callable, receiver, span);
    Ok(callable)
}

fn invoke(cx: &mut Compiler, callable: u16, receiver: u16, span: (u32, u32)) {
    cx.emit_variadic(
        Op::CallWithThis,
        &[
            Operand::Register(callable),
            Operand::Register(callable),
            Operand::Register(receiver),
        ],
        &Default::default(),
        span,
    );
}

pub(crate) fn initialize_base_instance(
    cx: &mut Compiler,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let class = class_binding(cx, CLASS_SELF_NAME, span)?;
    initialize_instance(cx, &class, None, span);
    Ok(())
}

/// A derived caller already has the result of Construct. Base entry only
/// loads the frame receiver when this class has instance elements.
pub(crate) fn initialize_instance(
    cx: &mut Compiler,
    class: &Resolved,
    bound: Option<u16>,
    span: (u32, u32),
) {
    let mark = cx.scratch;
    let Some(callable) = cx.load_sibling(class, INSTANCE_INITIALIZER, span) else {
        return;
    };
    let receiver = bound.unwrap_or_else(|| {
        let reg = cx.alloc_scratch();
        cx.emit_load_this(reg, span);
        reg
    });
    invoke(cx, callable, receiver, span);
    cx.reset_scratch(mark);
}

fn emit_instance_elements(
    cx: &mut Compiler,
    fields: &[&PropertyDefinition<'_>],
    brand: bool,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let receiver = cx.alloc_scratch();
    cx.emit_load_this(receiver, span);
    let mark = cx.scratch;
    // Install the private method holder before any initializer can use it.
    if brand {
        let key = load_class_binding(cx, PRIVATE_BRAND_BINDING, span)?;
        let home = load_class_binding(cx, SUPER_HOME_NAME, span)?;
        super::emit_define_member(cx, receiver, key, home, PRIVATE_FIELD, span);
        cx.reset_scratch(mark);
    }
    for (index, field) in fields.iter().enumerate() {
        let span = (field.span.start, field.span.end);
        let computed = field
            .computed
            .then(|| load_class_binding(cx, &super::field_key_binding_name(index), span))
            .transpose()?;
        emit_field(cx, field, computed, receiver, None)?;
        cx.reset_scratch(mark);
    }
    Ok(())
}

/// DefineField uses the same keys, naming and descriptors on both sides.
/// Static expressions run with the class as this, while their descriptors
/// live on its statics object. Instance code already runs on the receiver.
pub(super) fn emit_field(
    cx: &mut Compiler,
    field: &PropertyDefinition<'_>,
    computed: Option<u16>,
    target: u16,
    static_receiver: Option<(&str, u16)>,
) -> Result<(), CompileError> {
    let span = (field.span.start, field.span.end);
    let (key, name) = match computed {
        Some(key) => (key, None),
        None => super::emit_literal_key(cx, &field.key, span)?,
    };
    let value = match (&field.value, static_receiver) {
        (Some(expr), Some((class_name, class))) => emit_static_initializer(
            cx,
            class_name,
            class,
            ClassBody::Field(expr, name.as_deref()),
            span,
        )?,
        (Some(expr), None) => crate::expr::compile_expr_to(cx, expr, name.as_deref(), None, span)?,
        (None, _) => {
            let reg = cx.alloc_scratch();
            cx.emit(Op::LoadUndefined, [Operand::Register(reg)], span);
            reg
        }
    };
    if name.is_none()
        && field
            .value
            .as_ref()
            .is_some_and(crate::expr::object_array::expression_is_anonymous_function)
    {
        crate::property_key::emit_function_name(cx, value, key, "", span);
    }
    let definition = if matches!(field.key, PropertyKey::PrivateIdentifier(_)) {
        PRIVATE_FIELD
    } else {
        MemberDefinition::FIELD
    };
    super::emit_define_member(cx, target, key, value, definition, span);
    Ok(())
}
