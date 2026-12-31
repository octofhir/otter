//! Direct access to the immutable shape-selected bank of an own field.
//!
//! # Contents
//! - [`emit`] loads or stores one field with the VM's header-inclusive layout.
//! - Native probes cover both banks and immediate-addressing boundaries.
//!
//! # Invariants
//! - The caller proves the receiver shape and owns the store's write barrier.
//! - No storage address becomes an SSA value or survives a collecting call.
//! - Inline access needs one instruction; suffix access rereads its live handle.
//! - Int32 loads read four bytes under the defining field's summary proof.
//! - Only the caller's value register and reserved x16/x17 may be overwritten.
//!
//! # See also
//! - `otter_vm::object::FieldLocation` for bank and relative index ownership.
//! - [`super::Codegen`] for shape guards, canonical homes and GC boundaries.

use crate::field_access::FieldAccess;
use dynasmrt::{DynasmApi, aarch64::Assembler, dynasm};
use otter_vm::object::{FieldLayout, FieldLocation};

pub(super) fn emit(
    ops: &mut Assembler,
    layout: FieldLayout,
    object: u8,
    value: u8,
    field: FieldLocation,
    access: FieldAccess,
) {
    let (base, offset) = if field.is_inline() {
        (object, layout.inline_byte(field))
    } else {
        dynasm!(ops ; .arch aarch64
            ; ldr w17, [X(object), layout.slab_handle_byte]
            ; and x16, X(object), #0xffff_ffff_0000_0000
            ; add x17, x16, x17);
        (
            17,
            layout
                .slab_words_byte
                .checked_add(field.byte_offset())
                .expect("field offset fits VM layout"),
        )
    };
    let limit = if access == FieldAccess::LoadInt32 {
        16380
    } else {
        32760
    };
    if offset <= limit && offset % 8 == 0 {
        match access {
            FieldAccess::Store => dynasm!(ops ; .arch aarch64 ; str X(value), [X(base), offset]),
            FieldAccess::LoadTagged => {
                dynasm!(ops ; .arch aarch64 ; ldr X(value), [X(base), offset])
            }
            FieldAccess::LoadInt32 => {
                dynasm!(ops ; .arch aarch64 ; ldr W(value), [X(base), offset])
            }
        }
    } else {
        crate::template::arm64::values::emit_load_u64(ops, 16, u64::from(offset));
        match access {
            FieldAccess::Store => dynasm!(ops ; .arch aarch64 ; str X(value), [X(base), x16]),
            FieldAccess::LoadTagged => dynasm!(ops ; .arch aarch64 ; ldr X(value), [X(base), x16]),
            FieldAccess::LoadInt32 => dynasm!(ops ; .arch aarch64 ; ldr W(value), [X(base), x16]),
        }
    }
}

#[cfg(test)]
mod tests {
    #![expect(unsafe_code, reason = "invoke the native field probes")]

    use super::*;
    use crate::graph::field_fixture::{Bank, Fields};
    use dynasmrt::{AssemblyOffset, DynasmApi};

    #[test]
    fn int32_loads_clear_the_tag_in_both_banks_and_across_scaled_boundaries() {
        let layout = FieldLayout::current();
        let mut fields = Fields::new(layout);
        for field in [
            FieldLocation::inline(0),
            FieldLocation::inline(63),
            FieldLocation::overflow(0),
            FieldLocation::overflow(2045),
            FieldLocation::overflow(2046),
            FieldLocation::overflow(5000),
        ] {
            fields.seed_int32(field, -7);
            let mut ops = Assembler::new().unwrap();
            emit(&mut ops, layout, 0, 0, field, FieldAccess::LoadInt32);
            dynasm!(ops ; .arch aarch64 ; ret);
            let buffer = ops.finalize().unwrap();
            // SAFETY: this noncollecting probe only reads the fixture's live field.
            let probe: unsafe extern "C" fn(u64) -> u64 =
                unsafe { std::mem::transmute(buffer.ptr(AssemblyOffset(0))) };
            // SAFETY: object points into the fixture and its bank is initialized.
            assert_eq!(
                unsafe { probe(fields.receiver()) },
                u64::from((-7_i32) as u32),
                "{field:?}"
            );
        }
    }

    #[test]
    fn own_field_native_access_uses_the_live_bank_without_an_ssa_storage_pointer() {
        let layout = FieldLayout::current();
        let mut fields = Fields::new(layout);
        for field in [
            FieldLocation::inline(0),
            FieldLocation::inline(63),
            FieldLocation::overflow(0),
            FieldLocation::overflow(63),
            FieldLocation::overflow(5000),
        ] {
            let mut ops = Assembler::new().unwrap();
            emit(&mut ops, layout, 0, 1, field, FieldAccess::Store);
            let store_end = ops.offset().0;
            emit(&mut ops, layout, 0, 0, field, FieldAccess::LoadTagged);
            let load_end = ops.offset().0;
            dynasm!(ops ; .arch aarch64 ; ret);
            let buffer = ops.finalize().unwrap();
            // SAFETY: buffer contains a two-word native probe with no call or
            // collecting boundary; its argument points into the owned storage.
            let probe: unsafe extern "C" fn(u64, u64) -> u64 =
                unsafe { std::mem::transmute(buffer.ptr(AssemblyOffset(0))) };
            let expected = 0x1234_5678_abcd_ef01;
            assert_eq!(
                unsafe { probe(fields.receiver(), expected) },
                expected,
                "{field:?}"
            );
            assert_eq!(fields.read(field, Bank::First), expected);
            if field.is_inline() {
                assert_eq!(store_end, 4, "inline store is one instruction");
                assert_eq!(load_end - store_end, 4, "inline load is one instruction");
            } else if field.index() < 4090 {
                assert_eq!(store_end, 16, "suffix resolves its handle then stores");
                assert_eq!(
                    load_end - store_end,
                    16,
                    "suffix resolves its handle then loads"
                );
            }
        }
    }
}
