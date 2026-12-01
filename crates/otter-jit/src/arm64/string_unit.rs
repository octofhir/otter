//! AArch64 code-unit reads of flat strings, shared by every tier.
//!
//! # Contents
//! - [`emit_code_unit`] reads the code unit of a known string at an Int32
//!   index: a sequential Latin-1 or UTF-16 string, or a slice of one.
//! - [`emit_unit_string_load`] is `string[index]` for an element access: the
//!   isolate's shared one-unit string of a Latin-1 unit.
//!
//! # Invariants
//! - Every guard precedes the first write of the destination; a miss leaves
//!   the receiver, the key and the destination as they were.
//! - Ropes, external strings and units above `0xff` miss: their completion
//!   flattens or allocates in the runtime.
//! - Generated code reads the unit from the isolate's baked old-space table.
//!   The collector rewrites the live slots in place.
//!
//! # See also
//! - `otter_vm::string::JsString::unit_strings_addr` owns the table.
//! - `crate::graph::arm64` lowers `charCodeAt` through [`emit_code_unit`].

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, aarch64::Assembler, dynasm};
use otter_vm::{JitCompileSnapshot, jit::JitStringLayout};

use crate::artifact::relocation::{RelocationCapture, RelocationTarget};

/// `W(destination)` = the code unit of the string `X(receiver)` at the Int32
/// index `W(index)`, unsigned-compared against its length. The receiver must
/// already be known to be a string. Anything but a sequential string or a
/// slice of one branches to `miss` before `W(destination)` changes. Clobbers
/// `X(base)`, x16 and x17.
pub(crate) fn emit_code_unit(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    [receiver, index, base]: [u8; 3],
    destination: u8,
    miss: DynamicLabel,
) {
    let p = view.string_layout;
    dynasm!(ops ; .arch aarch64
        ; ldr w17, [X(receiver), p.string_len_byte]
        ; cmp W(index), w17
        ; b.hs =>miss
    );
    emit_in_bounds_code_unit(ops, view, [receiver, index, base], destination, miss);
}

/// Read a code unit after the caller has proved this index in bounds.
pub(crate) fn emit_in_bounds_code_unit(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    [receiver, index, base]: [u8; 3],
    destination: u8,
    miss: DynamicLabel,
) {
    let p = view.string_layout;
    let seq_wide = ops.new_dynamic_label();
    let slice_wide = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    let other = ops.new_dynamic_label();
    dynasm!(ops ; .arch aarch64
        ; ldrb w16, [X(receiver), p.string_repr_byte]
        ; cmp w16, u32::from(p.seq_latin1_tag) ; b.ne =>other
        ; add x16, XSP(receiver), p.string_body_size
        ; ldrb W(destination), [x16, W(index), uxtw] ; b =>done
        ; =>other
        ; tst w16, 1u32 << JitStringLayout::DIRECT_REPR_BIT ; b.eq =>miss
        ; tbz w16, JitStringLayout::SLICE_REPR_BIT, =>seq_wide
        // Preserve width in flags while resolving the view's current parent.
        ; tst w16, 1u32 << JitStringLayout::LATIN1_REPR_BIT
        ; ldp w16, w17, [X(receiver), p.sliced_parent_byte as i32]
        ; add w17, w17, W(index)
        ; and XSP(base), X(receiver), #0xffff_ffff_0000_0000
        ; add X(base), X(base), x16
        ; add x16, XSP(base), p.string_body_size
        ; b.eq =>slice_wide
        ; ldrb W(destination), [x16, w17, uxtw] ; b =>done
        ; =>slice_wide
        ; ldrh W(destination), [x16, w17, uxtw #1] ; b =>done
        ; =>seq_wide
        ; add x16, XSP(receiver), p.string_body_size
        ; ldrh W(destination), [x16, W(index), uxtw #1]
        ; =>done);
}

/// `X(destination)` = `X(receiver)[X(key)]` for a string receiver and a
/// nonnegative Int32 key below its length whose code unit is Latin-1: the
/// shared one-unit string. Any other
/// receiver, key or unit branches to `miss` with only the temporaries,
/// x16 and x17 changed. `destination` is written last, so it may alias any
/// operand.
pub(crate) fn emit_unit_string_load(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    [receiver, key]: [u8; 2],
    [index, base]: [u8; 2],
    raw_index: bool,
    destination: u8,
    miss: DynamicLabel,
) {
    debug_assert!(![receiver, key].contains(&index) && ![receiver, key].contains(&base));
    dynasm!(ops ; .arch aarch64
        ; tst X(receiver), #0xfffe_0000_0000_0007 ; b.ne =>miss ; cbz X(receiver), =>miss
        ; ldrb w16, [X(receiver)]
        ; cmp w16, u32::from(view.string_layout.string_type_tag) ; b.ne =>miss
    );
    if !raw_index {
        dynasm!(ops ; .arch aarch64
            ; asr x16, X(key), #49 ; cmn x16, #1 ; b.ne =>miss);
    }
    dynasm!(ops ; .arch aarch64
        ; mov W(index), W(key)
    );
    // A negative key compares above every length.
    emit_code_unit(ops, view, [receiver, index, base], index, miss);
    dynasm!(ops ; .arch aarch64 ; cmp WSP(index), #0xff ; b.hi =>miss);
    emit_cached_unit(ops, relocations, view, index, destination, miss);
}

/// Materialize a proved Latin-1 unit. The table is fixed for this isolate
/// and its entries are live GC roots. Snapshots without it always miss.
pub(crate) fn emit_cached_unit(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    index: u8,
    destination: u8,
    miss: DynamicLabel,
) {
    debug_assert_ne!(index, 16);
    if view.unit_string_table == 0 {
        dynasm!(ops ; .arch aarch64 ; b =>miss);
        return;
    }
    crate::template::arm64::values::emit_load_symbol_u64(
        ops,
        relocations,
        16,
        view.unit_string_table as u64,
        RelocationTarget::UnitStringTable,
    );
    dynasm!(ops ; .arch aarch64 ; ldr X(destination), [x16, W(index), uxtw #3]);
}
