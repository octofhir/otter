//! Import and meta-property expression lowering.
//!
//! # Contents
//! - [`compile_new_target`] / [`compile_import_meta`] — lower `new.target`
//!   and `import.meta`.
//! - [`compile_import`] — lowers dynamic `import()` expressions.
//!
//! # Invariants
//! - Instance field initializers and their arrows have no constructor target.
//! - A deferred call names its literal specifier. Only the linked module
//!   knows which requests were preloaded. Dynamic options run in the VM.
//!
//! # See also
//! - [`super`] — expression dispatch and shared helpers.

use crate::*;
use oxc_ast::ast::ImportExpression;

/// Instance initializers share a physical constructor frame but have their
/// own undefined `new.target`. Arrows inherit the initializer's binding.
pub(crate) fn compile_new_target(cx: &mut Compiler, span: (u32, u32)) -> u16 {
    let dst = cx.alloc_scratch();
    let op = if cx.in_field_initializer {
        Op::LoadUndefined
    } else {
        Op::LoadNewTarget
    };
    cx.emit(op, [Operand::Register(dst)], span);
    dst
}

/// `import.meta`. The runtime materialises it as a JsObject the linker
/// passes as the optional last argument. The module prologue stores it in a
/// module-scope slot, so nested functions reach it through their context
/// chain.
///
/// Spec: <https://tc39.es/ecma262/#prod-ImportMeta>
///       <https://tc39.es/ecma262/#sec-meta-properties-runtime-semantics-evaluation>
pub(crate) fn compile_import_meta(
    cx: &mut Compiler,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    if let Some(dst) = cx.load_internal(crate::compiler::IMPORT_META_BINDING, span) {
        return Ok(dst);
    }
    Err(CompileError::Unsupported {
        node: "`import.meta` outside an ES-module fragment".to_string(),
        span,
    })
}

pub(crate) fn compile_import(
    cx: &mut Compiler,
    imp: &ImportExpression<'_>,
) -> Result<u16, CompileError> {
    // Ordinary imports go through the VM, including preloaded literals.
    let span = (imp.span.start, imp.span.end);
    let is_defer_phase = matches!(imp.phase, Some(oxc_ast::ast::ImportPhase::Defer));
    // §13.3.10.1 EvaluateImportCall steps 2-4 — the specifier
    // expression evaluates first, then the options expression; an
    // abrupt completion from either propagates synchronously before
    // any import machinery runs.
    if is_defer_phase
        && imp.options.is_none()
        && let Expression::StringLiteral(lit) = unwrap_ts_expr(&imp.source)
        && let Some(specifier) = cx.module.literal_name(lit)
        && (cx
            .module
            .functions
            .first()
            .is_some_and(|root| root.module_plan.is_some())
            || cx.lazy_unit.is_some_and(|unit| unit.module_goal))
    {
        let target_const = cx.module.intern_name(specifier);
        let promise_dst = cx.alloc_scratch();
        cx.emit(
            Op::ImportDeferred,
            [
                Operand::Register(promise_dst),
                Operand::ConstIndex(target_const),
            ],
            span,
        );
        return Ok(promise_dst);
    }
    let spec_reg = compile_expr(cx, &imp.source, span)?;
    // §13.3.10.1 step 3 — the options expression evaluates after the
    // specifier; its value feeds the opcode's attribute validation.
    let options_reg = match &imp.options {
        Some(options) => compile_expr(cx, options, span)?,
        None => {
            let reg = cx.alloc_scratch();
            cx.emit(Op::LoadUndefined, [Operand::Register(reg)], span);
            reg
        }
    };
    let promise_dst = cx.alloc_scratch();
    cx.emit(
        Op::ImportNamespaceDynamic,
        [
            Operand::Register(promise_dst),
            Operand::Register(spec_reg),
            Operand::Register(options_reg),
        ],
        span,
    );
    Ok(promise_dst)
}
