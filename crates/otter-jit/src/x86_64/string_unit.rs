//! x86-64 code-unit reads of flat strings, shared by every tier.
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
//! - Generated code reads the unit from the isolate's Rust-owned root page.
//!   Each slot is a compressed offset of a tenured string.
//!
//! # See also
//! - `otter_vm::string::JsString::unit_strings_addr` owns the table.
//! - `crate::graph::x86_64` lowers `charCodeAt` through [`emit_code_unit`].

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
use otter_vm::{JitCompileSnapshot, jit::JitStringLayout};

use crate::artifact::relocation::{RelocationCapture, RelocationTarget};

/// `Rd(destination)` = the code unit of the string `Rq(receiver)` at the
/// Int32 index `Rd(index)`, unsigned-compared against its length. The
/// receiver must already be known to be a string. Anything but a sequential
/// string or a slice of one jumps to `miss` before `Rd(destination)`
/// changes. Clobbers `Rq(base)`, r10 and r11.
pub(crate) fn emit_code_unit(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    [receiver, index, base]: [u8; 3],
    destination: u8,
    miss: DynamicLabel,
) {
    let p = view.string_layout;
    dynasm!(ops ; .arch x64
        ; cmp Rd(index), [Rq(receiver) + p.string_len_byte as i32] ; jae =>miss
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
    dynasm!(ops ; .arch x64
        ; mov r11d, Rd(index)
        ; movzx r10d, BYTE [Rq(receiver) + p.string_repr_byte as i32]
        ; cmp r10d, i32::from(p.seq_latin1_tag) ; jne =>other
        ; movzx Rd(destination), BYTE [Rq(receiver) + r11 + p.tail_byte as i32]
        ; jmp =>done
        ; =>other
        ; test r10b, 1i8 << JitStringLayout::DIRECT_REPR_BIT ; jz =>miss
        ; test r10b, 1i8 << JitStringLayout::SLICE_REPR_BIT ; jz =>seq_wide
        ; add r11d, [Rq(receiver) + p.tail_byte as i32]
        ; mov Rq(base), QWORD 0xffff_ffff_0000_0000_u64 as i64
        ; and Rq(base), Rq(receiver)
        ; test r10b, 1i8 << JitStringLayout::LATIN1_REPR_BIT
        ; mov r10d, [Rq(receiver) + p.sliced_parent_byte as i32]
        ; lea Rq(base), [Rq(base) + r10]
        ; jz =>slice_wide
        ; movzx Rd(destination), BYTE [Rq(base) + r11 + p.tail_byte as i32] ; jmp =>done
        ; =>slice_wide
        ; movzx Rd(destination), WORD [Rq(base) + r11 * 2 + p.tail_byte as i32] ; jmp =>done
        ; =>seq_wide
        ; movzx Rd(destination), WORD [Rq(receiver) + r11 * 2 + p.tail_byte as i32]
        ; =>done);
}

/// `Rq(destination)` = `Rq(receiver)[Rq(key)]` for a string receiver and a
/// nonnegative Int32 key below its length whose code unit is Latin-1: the
/// shared one-unit string. Any other
/// receiver, key or unit jumps to `miss` with only the temporaries, r10 and
/// r11 changed. `destination` is written last, so it may alias any operand.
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
    dynasm!(ops ; .arch x64
        ; mov r10, QWORD otter_vm::value::tag::NOT_CELL_MASK as i64
        ; test Rq(receiver), r10 ; jnz =>miss
        ; test Rq(receiver), Rq(receiver) ; jz =>miss
        ; cmp BYTE [Rq(receiver)], view.string_layout.string_type_tag as i8 ; jne =>miss
    );
    if !raw_index {
        dynasm!(ops ; .arch x64 ; mov r10, Rq(key) ; sar r10, 49 ; cmp r10, -1 ; jne =>miss);
    }
    dynasm!(ops ; .arch x64
        ; mov Rd(index), Rd(key)
    );
    // A negative key compares above every length.
    emit_code_unit(ops, view, [receiver, index, base], index, miss);
    dynasm!(ops ; .arch x64 ; cmp Rd(index), 0xff ; ja =>miss);
    // Keep the receiver intact until its high word has been captured.
    // The page contains compressed roots from the receiver's own isolate.
    if !emit_unit_page(ops, relocations, view, miss) {
        return;
    }
    dynasm!(ops ; .arch x64
        ; mov r10d, [r10 + Rq(index) * 4]
        ; mov r11, QWORD 0xffff_ffff_0000_0000_u64 as i64
        ; and r11, Rq(receiver)
        ; lea Rq(destination), [r11 + r10]
    );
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
    debug_assert_ne!(index, 10);
    if view.cage_base == 0 {
        dynasm!(ops ; .arch x64 ; jmp =>miss);
        return;
    }
    if !emit_unit_page(ops, relocations, view, miss) {
        return;
    }
    dynasm!(ops ; .arch x64 ; mov Rd(destination), [r10 + Rq(index) * 4]);
    let base = if destination == 10 { 11 } else { 10 };
    crate::x86_64::values::emit_load_symbol_u64(
        ops,
        relocations,
        base,
        view.cage_base as u64,
        RelocationTarget::GcCageBase,
    );
    dynasm!(ops ; .arch x64 ; add Rq(destination), Rq(base));
}

fn emit_unit_page(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    miss: DynamicLabel,
) -> bool {
    if view.unit_string_table == 0 {
        dynasm!(ops ; .arch x64 ; jmp =>miss);
        return false;
    }
    crate::x86_64::values::emit_load_symbol_u64(
        ops,
        relocations,
        10,
        view.unit_string_table as u64,
        RelocationTarget::UnitStringTable,
    );
    true
}
