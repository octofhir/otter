//! AArch64 dense Array element addressing shared by both native tiers.
//!
//! # Contents
//! - [`emit_dense_base`] after a dense length or capacity proof.
//! - [`emit_nullable_base`] for views formed before testing the index.
//!
//! # Invariants
//! A slab handle contains the low 32 bits of the header address. The receiver
//! supplies the aligned cage prefix even if the result reuses its register.
//! The resulting data address is valid only until a move or storage change.
//! Neither path changes NZCV.
//!
//! # See also
//! - [`JitArrayStorage`] owns the shell and slab offsets.

use dynasmrt::{DynasmApi, DynasmLabelApi, aarch64::Assembler, dynasm};
use otter_vm::jit::JitArrayStorage;

/// The caller proved a nonempty dense prefix or positive writable capacity.
/// Clobbers x17. A nonzero logical length alone does not suffice.
pub(crate) fn emit_dense_base(ops: &mut Assembler, array: u8, base: u8) {
    emit_base(
        ops,
        array,
        base,
        JitArrayStorage::current().slab_byte,
        17,
        false,
    );
}

/// Preserve a missing slab as zero even for a sparse Array with positive length.
pub(crate) fn emit_nullable_base(
    ops: &mut Assembler,
    array: u8,
    base: u8,
    slab_byte: u32,
    scratch: u8,
) {
    emit_base(ops, array, base, slab_byte, scratch, true);
}

fn emit_base(
    ops: &mut Assembler,
    array: u8,
    base: u8,
    slab_byte: u32,
    scratch: u8,
    nullable: bool,
) {
    debug_assert!(scratch != array && scratch != base);
    dynasm!(ops ; .arch aarch64
        ; and XSP(scratch), X(array), #0xffff_ffff_0000_0000
        ; ldr W(base), [X(array), slab_byte]);
    if nullable {
        dynasm!(ops ; .arch aarch64 ; cbz W(base), >empty_slab);
    }
    dynasm!(ops ; .arch aarch64
        ; add XSP(scratch), XSP(scratch), JitArrayStorage::DATA_BYTE
        ; add X(base), X(scratch), X(base)
        ; empty_slab:);
}
