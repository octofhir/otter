//! Identifier expression lowering.
//!
//! # Contents
//! - [`compile_identifier`] — resolves identifier reads through their environments.
//!
//! # Invariants
//! - Mutable global references use ordinary binding lookup; names never stand
//!   in for a canonical callable or constructor identity.
//!
//! # See also
//! - [`super`] — expression dispatch and shared helpers.

use crate::*;
use oxc_ast::ast::IdentifierReference;

pub(crate) fn compile_identifier(
    cx: &mut Compiler,
    id: &IdentifierReference<'_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let _ = span;
    let span = (id.span.start, id.span.end);
    // Immutable global value properties may fold only after proving that no
    // lexical, imported, eval-extension, or `with` binding intercepts the name.
    let immutable_global = matches!(id.name.as_str(), "NaN" | "Infinity")
        && cx.active_with_envs.is_empty()
        && matches!(
            cx.resolve_ref(id.name.as_str()),
            crate::compiler::NameRef::Global(None)
        )
        && find_module_import_binding(cx, id.name.as_str()).is_none();
    match id.name.as_str() {
        _ if !immutable_global => {}
        "NaN" => {
            let dst = cx.alloc_scratch();
            let const_idx = cx.intern_number_constant(f64::NAN);
            cx.emit(
                Op::LoadNumber,
                [Operand::Register(dst), Operand::ConstIndex(const_idx)],
                span,
            );
            return Ok(dst);
        }
        "Infinity" => {
            let dst = cx.alloc_scratch();
            let const_idx = cx.intern_number_constant(f64::INFINITY);
            cx.emit(
                Op::LoadNumber,
                [Operand::Register(dst), Operand::ConstIndex(const_idx)],
                span,
            );
            return Ok(dst);
        }
        _ => {}
    }
    if !cx.active_with_envs.is_empty() {
        let active_with_envs = cx.active_with_envs.clone();
        return compile_identifier_with_envs(cx, id.name.as_str(), &active_with_envs, span);
    }
    compile_identifier_without_with(cx, id.name.as_str(), span)
}

#[cfg(test)]
#[path = "identifier_tests.rs"]
mod tests;

fn compile_identifier_with_envs(
    cx: &mut Compiler,
    name: &str,
    active_with_envs: &[crate::with_statement::WithEnv],
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let dst = cx.alloc_scratch();
    let probe = emit_with_binding_probe(cx, name, active_with_envs, span)?;
    let mut with_done = None;
    if let Some(probe) = &probe {
        let fallback = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(probe.found_reg), span);
        crate::with_statement::emit_with_get_binding_value(cx, dst, probe.object_reg, name, span);
        with_done = Some(cx.emit_branch_placeholder(Op::Jump, None, span));
        cx.patch_branch_to_here(fallback);
    }
    let fallback = compile_identifier_without_with(cx, name, span)?;
    cx.emit_move(dst, fallback, span);
    if let Some(done) = with_done {
        cx.patch_branch_to_here(done);
    }
    Ok(dst)
}

/// The frame register a plain identifier already lives in, when reading it
/// needs no emitted instruction at all.
///
/// A [`BindingStorage::Register`] binding *is* the frame slot, so
/// `compile_identifier` would lower a read of it to a single `Move`
/// copying that slot into a temporary. An operator that reads its operands out
/// of the register file before it coerces either one can address the slot
/// directly instead, making the copy dead.
///
/// Returns `None` for every shape that needs real lowering: a `with` scope in
/// effect, the `NaN` / `Infinity` pseudo-globals, a module import, a context
/// slot, a global, or a binding still in its temporal dead zone. Callers
/// must additionally ensure no user code can run between this read and the
/// operator, or the slot could be reassigned before the operator reads it.
pub(crate) fn borrowed_local_register(cx: &Compiler, name: &str) -> Option<u16> {
    if !cx.active_with_envs.is_empty() {
        return None;
    }
    if matches!(name, "NaN" | "Infinity") {
        return None;
    }
    if crate::module_state::find_module_import_binding(cx, name).is_some() {
        return None;
    }
    let info = cx.lookup_binding(name)?;
    if !info.initialized {
        return None;
    }
    match info.storage {
        BindingStorage::Register { reg } => Some(reg),
        BindingStorage::Slot { .. } => None,
    }
}

pub(crate) fn compile_identifier_without_with(
    cx: &mut Compiler,
    name: &str,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    // Module-mode identifier resolution: imported aliases
    // resolve to a live read of the source module's binding.
    //
    // Spec: <https://tc39.es/ecma262/#sec-getidentifierreference>
    //       <https://tc39.es/ecma262/#sec-module-environment-records-getbindingvalue-n-s>
    if let Some(binding) = find_module_import_binding(cx, name) {
        // `import * as ns` binds to the Module Namespace Exotic Object
        // (§10.4.6), resolved from the specifier. A `import defer * as ns`
        // binding instead reads its dedicated deferred namespace slot.
        if binding.is_namespace && !binding.is_deferred {
            let dst = cx.alloc_scratch();
            let target = import_target_constant(cx, &binding.request);
            let target_const = cx.intern_string_constant(&target);
            cx.emit(
                Op::ImportNamespace,
                [
                    Operand::Register(dst),
                    Operand::ConstIndex(target_const),
                    Operand::Imm32(otter_bytecode::NamespaceMode::Namespace as i32),
                ],
                span,
            );
            return Ok(dst);
        }
        if binding.is_namespace {
            return crate::statements::load_import_record(cx, binding.record, span);
        }
        // §9.1.1.5 GetBindingValue — read the named import through the
        // source module's §16.2.1.6 ResolveExport table so a re-exported
        // / star-exported name observes the *defining* module's live
        // binding (raising ReferenceError if it is still in its TDZ).
        let source_url = import_target_constant(cx, &binding.request);
        let url_const = cx.intern_string_constant(&source_url);
        let name_const = cx.intern_string_constant(&binding.source_name);
        let dst = cx.alloc_scratch();
        cx.emit(
            Op::LoadImportBinding,
            [
                Operand::Register(dst),
                Operand::ConstIndex(url_const),
                Operand::ConstIndex(name_const),
            ],
            span,
        );
        return Ok(dst);
    }
    // §9.1.2.1 GetIdentifierReference: a register, a context slot (probing
    // eval extensions that may shadow it), or the global environment.
    let reference = cx.resolve_ref(name);
    let dst = cx.alloc_scratch();
    cx.emit_name_load(dst, name, &reference, false, span);
    Ok(dst)
}
