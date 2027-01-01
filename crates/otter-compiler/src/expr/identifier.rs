//! Identifier expression lowering.
//!
//! # Contents
//! - [lower_identifier] resolves reads, typeof and call receivers in one pass.
//! - Borrowing and numeric hints consume the same resolved local binding.
//!
//! # Invariants
//! - Mutable global references use ordinary binding lookup; names never stand
//!   in for a canonical callable or constructor identity.
//!
//! # See also
//! - [`super`] — expression dispatch and shared helpers.

use super::{ExprValue, ResultUse};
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
    let (result, receiver) = lower_identifier(cx, name, ResultUse::Value(None), typeof_mode, span)?;
    Ok((result.reg, receiver))
}

/// A local shadows pseudo-globals just like any other binding. The
/// reference owns the choice between a binding, import and global.
pub(super) fn lower_identifier(
    cx: &mut Compiler,
    name: &str,
    usage: ResultUse,
    typeof_mode: bool,
    span: (u32, u32),
) -> Result<(ExprValue, Option<u16>), CompileError> {
    let reference = IdentifierReference::prepare(cx, name, IdentifierUse::Read, span)?;
    let local = reference.local_binding();
    let number = local.is_some_and(|info| info.type_hint == TypeHint::Number);
    let reg = if let Some(BindingInfo {
        storage: BindingStorage::Register { reg },
        initialized: true,
        ..
    }) = local
        && usage.can_borrow(cx, name, span.1)
    {
        reg
    } else {
        let dst = usage.destination().unwrap_or_else(|| cx.alloc_scratch());
        reference.load(cx, dst, typeof_mode, span);
        dst
    };
    Ok((ExprValue { reg, number }, reference.receiver()))
}

#[cfg(test)]
#[path = "identifier_tests.rs"]
mod tests;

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
