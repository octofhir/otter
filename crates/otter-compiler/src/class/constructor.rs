//! Constructor lowering and instance-field initialization for classes.
//!
//! # Contents
//! - [`compile_synthetic_constructor`] - synthesize default base and derived constructors.
//! - [`compile_class_constructor`] - compile user-written constructors with field initialization.
//! - [`emit_instance_field_inits`] - emit instance field stores against `this`.
//!
//! # Invariants
//! - Literal keys and function names share the class element lowering.
//! - Instance fields are initialized at the class-constructor points required by class evaluation.
//! - Derived constructors initialize fields after the top-level `super(...)` call when present.
//! - Constructors compile through the shared function lowering, so their
//!   scopes, contexts, and a `DerivedThis` slot follow the same rules as any
//!   function.
//!
//! # See also
//! - [`super`]

use super::load_synthetic_capture;
use crate::*;

const PRIVATE_FIELD: otter_bytecode::MemberDefinition = otter_bytecode::MemberDefinition {
    kind: otter_bytecode::MemberKind::PrivateField,
    ..otter_bytecode::MemberDefinition::FIELD
};

/// Synthesize the default constructor: an empty base-class body, or
/// `constructor(...args) { super(...args); }` for a derived class, with the
/// instance-field initializers inline.
pub(crate) fn compile_synthetic_constructor(
    parent: &mut Compiler,
    name: &str,
    span: (u32, u32),
    injection: FieldInjection<'_, '_>,
) -> Result<ClosureRecord, CompileError> {
    let is_derived = injection.is_derived;
    let module = Rc::clone(&parent.top_mut().module);
    let mut child = FunctionContext::new(Rc::clone(&module))
        .with_strict(true)
        .with_module_url(parent.module_url.clone());
    // A direct eval inside a field initializer runs with this constructor
    // frame as its caller (§19.2.1.3).
    let contains_direct_eval = injection.contains_eval;
    if contains_direct_eval {
        child.captured_names.insert("arguments".to_string());
    }
    child.contains_direct_eval = contains_direct_eval;
    child.new_target_allowed = true;
    child.super_binding = injection.super_binding();
    let parent_ctx = parent.innermost_ctx();
    child.closure_context_empty =
        parent_ctx == crate::scope::CtxReg::Closure && parent.closure_context_empty;
    parent.push(child);
    parent.enter_scope_with_flags(
        otter_bytecode::ScopeKind::Body,
        otter_bytecode::ScopeFlags {
            strict: true,
            var_scope: true,
            has_extension: false,
        },
    );

    let function_id = module.borrow_mut().push_function(Function {
        name: name.into(),
        span,
        is_strict: true,
        has_rest: is_derived,
        is_derived_constructor: is_derived,
        module_url: parent.module_url.as_str().into(),
        ..Default::default()
    });

    let body: Result<(), CompileError> = (|| {
        if is_derived {
            let super_ctor = super::super_ops::load_super_constructor(parent, span)?;
            let args_reg = parent.alloc_scratch();
            parent.emit(Op::CollectRest, [Operand::Register(args_reg)], span);
            let dst = parent.alloc_scratch();
            parent.emit(
                Op::SuperConstructSpread,
                [
                    Operand::Register(dst),
                    Operand::Register(super_ctor),
                    Operand::Register(args_reg),
                ],
                span,
            );
            // §13.3.7.3 steps 7–9 — bind `this` so the field initializers
            // below (and the implicit return) see the constructed value.
            parent.emit(Op::BindThisValue, [Operand::Register(dst)], span);
            emit_instance_field_inits(parent, &injection)?;
            parent.emit(Op::Return, [Operand::Register(dst)], span);
        } else {
            emit_instance_field_inits(parent, &injection)?;
            parent.emit(Op::ReturnUndefined, [], span);
        }
        Ok(())
    })();
    parent.exit_scope();
    let child = parent.pop();
    body?;
    let needs_context = parent.finish_body(child, function_id, "function")?;
    Ok(ClosureRecord {
        function_id,
        ctx: parent_ctx,
        needs_context,
        is_arrow: false,
    })
}

/// Compile a user-written class constructor; instance fields initialize
/// inline — before parameter binding for a base class, after the
/// statement-level `super(...)` for a derived class.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-initializeinstanceelements>
pub(crate) fn compile_class_constructor(
    parent: &mut Compiler,
    name: &str,
    method: &oxc_ast::ast::MethodDefinition<'_>,
    injection: FieldInjection<'_, '_>,
) -> Result<ClosureRecord, CompileError> {
    compile_function_impl(
        parent,
        FunctionSpec {
            name,
            params: &method.value.params,
            body: method.value.body.as_deref().map(crate::body::Body::Block),
            span: (method.span.start, method.span.end),
            is_async: method.value.r#async,
            is_generator: false,
            force_strict: true,
            is_arrow: false,
            nfe_self: false,
            constructor: Some(injection),
        },
    )
}

/// Emit the instance brand and every field initializer against `this`
/// per §15.7.10 InitializeFieldsForReceiver.
pub(crate) fn emit_instance_field_inits(
    cx: &mut Compiler,
    injection: &FieldInjection<'_, '_>,
) -> Result<(), CompileError> {
    // §15.7.10 — field initializers are their own function-like code
    // with no [[NewTarget]]; a direct eval there observes
    // `new.target` as `undefined`.
    // The field has an instance home, but no constructor's super() permission.
    let saved_home = cx.super_binding;
    cx.super_binding = otter_bytecode::SuperBinding::Instance;
    let saved_field_init = cx.in_field_initializer;
    cx.in_field_initializer = true;
    let result = emit_instance_field_inits_inner(cx, injection);
    cx.in_field_initializer = saved_field_init;
    cx.super_binding = saved_home;
    result
}

fn emit_instance_field_inits_inner(
    cx: &mut Compiler,
    injection: &FieldInjection<'_, '_>,
) -> Result<(), CompileError> {
    // §7.3.29 — brand the instance when the class declares private
    // methods; a second branding of the same object throws.
    if let Some(location) = injection.brand {
        let span = (0, 0);
        let key_reg = cx
            .load_at(location, crate::class::PRIVATE_BRAND_BINDING, span)
            .expect("the declaring class owns the brand");
        let this_reg = cx.alloc_scratch();
        cx.emit_load_this(this_reg, span);
        // The class home is also the holder for branded receivers whose
        // own prototype chain does not include the class prototype.
        let brand_value = load_synthetic_capture(cx, super::SUPER_HOME_NAME, span)?;
        super::emit_define_member(cx, this_reg, key_reg, brand_value, PRIVATE_FIELD, span);
    }
    for (idx, p) in injection.fields.iter().enumerate() {
        // Register recycling: nothing emitted for one field-init
        // survives into the next (key/value/this are all consumed by
        // the define), so a class with thousands of fields stays
        // within the u16 register window.
        let scratch_mark = cx.scratch;
        let pspan = (p.span.start, p.span.end);
        let (key_reg, static_key_name) = if p.computed {
            let binding = super::field_key_binding_name(idx);
            (load_synthetic_capture(cx, &binding, pspan)?, None)
        } else {
            super::emit_literal_key(cx, &p.key, pspan)?
        };
        let value_reg = match &p.value {
            Some(expr) => match &static_key_name {
                Some(name) => crate::expr::compile_expr_with_inferred_name(cx, expr, name, pspan)?,
                None => compile_expr(cx, expr, pspan)?,
            },
            None => {
                let dst = cx.alloc_scratch();
                cx.emit(Op::LoadUndefined, [Operand::Register(dst)], pspan);
                dst
            }
        };
        let this_reg = cx.alloc_scratch();
        cx.emit_load_this(this_reg, pspan);
        let definition = if matches!(p.key, oxc_ast::ast::PropertyKey::PrivateIdentifier(_)) {
            PRIVATE_FIELD
        } else {
            if static_key_name.is_none() {
                super::name_field_initializer(cx, p, value_reg, key_reg, pspan);
            }
            otter_bytecode::MemberDefinition::FIELD
        };
        super::emit_define_member(cx, this_reg, key_reg, value_reg, definition, pspan);
        cx.reset_scratch(scratch_mark);
    }
    Ok(())
}
