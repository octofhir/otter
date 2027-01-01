//! Identifier expression lowering.
//!
//! # Contents
//! - [`compile_identifier_reference`] — resolve reads, typeof and call receivers.
//!
//! # Invariants
//! - Mutable global references use ordinary binding lookup; names never stand
//!   in for a canonical callable or constructor identity.
//!
//! # See also
//! - [`super`] — expression dispatch and shared helpers.

use crate::identifier_reference::{IdentifierReference, IdentifierUse};
use crate::*;

pub(crate) fn compile_identifier(
    cx: &mut Compiler,
    name: &str,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    Ok(compile_identifier_reference(cx, name, false, span)?.0)
}

/// A with binding supplies both the value and the receiver for a call.
/// Resolve the lexical fallback once, before emitting either branch.
pub(crate) fn compile_identifier_reference(
    cx: &mut Compiler,
    name: &str,
    typeof_mode: bool,
    span: (u32, u32),
) -> Result<(u16, Option<u16>), CompileError> {
    let dst = cx.alloc_scratch();
    let reference = IdentifierReference::prepare(cx, name, IdentifierUse::Read, span)?;
    reference.load(cx, dst, typeof_mode, span);
    Ok((dst, reference.receiver()))
}

#[cfg(test)]
#[path = "identifier_tests.rs"]
mod tests;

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
/// must ensure the binding cannot be reassigned before consumption.
pub(crate) fn borrowed_local_register(cx: &Compiler, name: &str) -> Option<u16> {
    if cx.has_with {
        return None;
    }
    if matches!(name, "NaN" | "Infinity") {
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

/// Read a live module import after excluding shadowing lexical bindings.
pub(crate) fn emit_import_read(
    cx: &mut Compiler,
    dst: u16,
    binding: &ImportBinding,
    span: (u32, u32),
) {
    let (op, target, operand) = match binding {
        ImportBinding::Named { target, name } => (
            Op::LoadImportBinding,
            target,
            Operand::ConstIndex(cx.intern_string_constant(name)),
        ),
        ImportBinding::Namespace { target, deferred } => {
            use otter_bytecode::NamespaceMode;
            let mode = if *deferred {
                NamespaceMode::Deferred
            } else {
                NamespaceMode::Namespace
            };
            (Op::ImportNamespace, target, Operand::Imm32(mode as i32))
        }
    };
    let url = cx.intern_string_constant(target);
    cx.emit(
        op,
        [Operand::Register(dst), Operand::ConstIndex(url), operand],
        span,
    );
}
