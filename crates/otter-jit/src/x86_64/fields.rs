//! Shape-selected object storage geometry shared by x86-64 native tiers.
//!
//! # Contents
//! - Explicit-register field-bank and compressed prototype materialization.
//! - Dense array data resolved from the shell's traced slab handle.
//! - Fused own-field loads and stores without a movable SSA storage pointer.
//!
//! # Invariants
//! - Receivers name decompressed GC headers; VM layouts include the header.
//! - A proved shape fixes the bank and index, including the persistent prefix.
//! - Suffix handles are reread for each access and never retained across calls.
//! - Int32 loads read only the proved numeric payload and clear high GP bits.
//! - Symbol addresses keep their full-width artifact relocation identity.
//!
//! # See also
//! - `otter_vm::object::FieldLocation` owns bank and slot-to-byte conversion.
//! - [`super::values`] owns immediate and symbolic address materialization.

use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
use otter_vm::{
    JitCompileSnapshot,
    jit::JitArrayStorage,
    object::{FieldLayout, FieldLocation},
};

use super::values::{emit_load_symbol_u64, emit_load_u64};
use crate::artifact::relocation::{RelocationCapture, RelocationTarget};
use crate::field_access::FieldAccess;

/// Resolve the slab after a positive length or capacity check. Clobbers
/// r11 and flags. Callers have a dedicated temporary for the data address.
pub(crate) fn emit_dense_data(ops: &mut Assembler, receiver: u8, destination: u8) {
    let byte = JitArrayStorage::current().slab_byte;
    emit_slab_data(ops, receiver, destination, byte, false);
}

/// A base read can precede the bounds guard. Preserve a null slab even for
/// an Array with a nonzero logical length. The result may alias the receiver.
pub(crate) fn emit_nullable_dense_data(
    ops: &mut Assembler,
    receiver: u8,
    destination: u8,
    byte: u32,
) {
    if receiver == destination {
        emit_slab_data(ops, receiver, 10, byte, true);
        dynasm!(ops ; .arch x64 ; mov Rq(destination), r10);
    } else {
        emit_slab_data(ops, receiver, destination, byte, true);
    }
}

// Both addresses share the cage's upper 32 bits. Subtracting the receiver's
// low word gives a signed displacement even for earlier slabs.
fn emit_slab_data(ops: &mut Assembler, receiver: u8, destination: u8, byte: u32, nullable: bool) {
    debug_assert_ne!(receiver, destination);
    debug_assert_ne!(receiver, 11);
    debug_assert_ne!(destination, 11);
    dynasm!(ops ; .arch x64
        ; mov r11d, Rd(receiver)
        ; mov Rd(destination), [Rq(receiver) + byte as i32]);
    if nullable {
        dynasm!(ops ; .arch x64 ; test Rd(destination), Rd(destination) ; jz >absent);
    }
    dynasm!(ops ; .arch x64
        ; sub Rq(destination), r11
        ; lea Rq(destination), [Rq(receiver) + Rq(destination) + JitArrayStorage::DATA_BYTE as i32]);
    if nullable {
        dynasm!(ops ; .arch x64 ; absent:);
    }
}

/// Materialize the first word of a shape-proven bank in `destination`.
pub(crate) fn emit_field_base(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    header: u8,
    destination: u8,
    scratch: u8,
    field: FieldLocation,
) {
    debug_assert_ne!(destination, scratch);
    if field.is_inline() {
        dynasm!(ops ; .arch x64 ; lea Rq(destination), [Rq(header) + view.field_layout.inline_values_byte as i32]);
    } else {
        dynasm!(ops ; .arch x64 ; mov Rd(scratch), [Rq(header) + view.field_layout.slab_handle_byte as i32]);
        emit_load_symbol_u64(
            ops,
            relocations,
            destination,
            view.cage_base as u64,
            RelocationTarget::GcCageBase,
        );
        dynasm!(ops ; .arch x64
            ; add Rq(destination), Rq(scratch)
            ; add Rq(destination), view.field_layout.slab_words_byte as i32);
    }
}

/// Load an object's compressed prototype. `destination` may alias `object`.
pub(crate) fn emit_load_prototype(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    destination: u8,
    object: u8,
    cage: u8,
) {
    debug_assert_ne!(destination, cage);
    dynasm!(ops ; .arch x64
        ; mov Rd(destination), [Rq(object) + view.object_shape_byte as i32]
        ; mov Rd(destination), [Rq(cage) + Rq(destination) + view.shape_prototype_byte as i32]);
}

/// Load or store one shape-owned field, clobbering only r10/r11 and a load result.
pub(crate) fn emit_own_field(
    ops: &mut Assembler,
    layout: FieldLayout,
    object: u8,
    value: u8,
    field: FieldLocation,
    access: FieldAccess,
) {
    let (base, offset) = if field.is_inline() {
        (object, u64::from(layout.inline_byte(field)))
    } else {
        dynasm!(ops ; .arch x64 ; mov r11d, [Rq(object) + layout.slab_handle_byte as i32]);
        emit_load_u64(ops, 10, 0xffff_ffff_0000_0000);
        dynasm!(ops ; .arch x64 ; and r10, Rq(object) ; add r11, r10);
        (
            11,
            u64::from(layout.slab_words_byte) + u64::from(field.byte_offset()),
        )
    };
    if let Ok(offset) = i32::try_from(offset) {
        match access {
            FieldAccess::Store => dynasm!(ops ; .arch x64 ; mov [Rq(base) + offset], Rq(value)),
            FieldAccess::LoadTagged => {
                dynasm!(ops ; .arch x64 ; mov Rq(value), [Rq(base) + offset])
            }
            FieldAccess::LoadInt32 => dynasm!(ops ; .arch x64 ; mov Rd(value), [Rq(base) + offset]),
        }
    } else {
        emit_load_u64(ops, 10, offset);
        match access {
            FieldAccess::Store => dynasm!(ops ; .arch x64 ; mov [Rq(base) + r10], Rq(value)),
            FieldAccess::LoadTagged => dynasm!(ops ; .arch x64 ; mov Rq(value), [Rq(base) + r10]),
            FieldAccess::LoadInt32 => dynasm!(ops ; .arch x64 ; mov Rd(value), [Rq(base) + r10]),
        }
    }
}
