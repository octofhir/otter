//! Native primitive string concatenation on the target's one nursery LAB.
//!
//! # Contents
//! - Empty identity, short width-preserving flat concatenation and bounded Cons.
//! - Reuse of private flat and buffered Latin-1 tails.
//! - Packed two- to four-unit Latin-1 construction.
//! - A short Latin-1 substring of a sequential Latin-1 string.
//! - VM-owned payload length/hash and complete initialized cell publication.
//! - Allocation-site placement: tracked young cells, old cells, or a site
//!   record read at run time by code many sites share.
//!
//! # Invariants
//! All tag/length/depth/limit misses precede candidate writes. Inputs are explicit
//! immutable homes/constants or registers outside the declared temporary bank.
//! Fits never collect, call Rust, widen a source body or retain an interior data
//! pointer beyond this operation. Every byte/padding word is initialized before
//! the single top store; the result is committed late by the tier's caller.
//! Only four declared GP temporaries plus the target's reserved GP/FP scratch
//! registers and flags are clobbered. String geometry/hash/header bits are VM data.
//! An old cons leaves its two child edges to its caller, which takes the
//! write barrier for each (the remembered set for a young child, the
//! insertion barrier for a white one while marking runs) before anything
//! else runs. A tenured site read at run time misses before any write.
//!
//! Flat strings keep the length in GP scratch through the LAB probe and retain
//! the probed buffer and new top through payload initialization. Cons and
//! buffered strings carry length and depth through the probe in FP scratch.
//! All string kinds initialize the common depth byte, zero for leaves.
//! Bounded copies stay inside the initialized source payload. Latin-1
//! widening initializes each full destination unit.
//!
//! # See also
//! - `otter_vm::jit::JitStringLayout` owns the current physical string recipe.
//! - `super` owns the shared LAB probe, publication and per-type accounting.

use super::{emit_bump_probe_in, emit_publish, emit_value, validate_inputs};
use crate::allocation::{AllocationValue, ConcatInputs, ConcatPlacement, LabRegisters};
use crate::entry::{ALLOC_WINDOW_LAB_OFFSET, ALLOC_WINDOW_OLD_LAB_OFFSET};
use crate::x86_64::values::emit_load_u64;
use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
use otter_vm::jit::{
    JIT_GC_YOUNG_FLAG, JIT_HEADER_FLAGS_BYTE, JIT_SITE_CREATED_OFFSET, JIT_SITE_DECIDED_BIT,
    JIT_SITE_DECISION_OFFSET, JitSiteMode, JitStringLayout,
};

const SITE_ID_OFFSET: i32 = otter_vm::jit::JIT_SITE_ID_OFFSET as i32;
const HEADER_SITE_BYTES: i32 = otter_vm::jit::JIT_HEADER_SITE_BYTES as i32;
const TENURE: i8 = otter_vm::jit::JIT_SITE_TENURE as i8;
const YOUNG: ConcatPlacement = ConcatPlacement::Site(otter_vm::jit::JitAllocationSite {
    id: 0,
    record: 0,
    mode: JitSiteMode::Young,
});

fn lab_offset(placement: ConcatPlacement) -> u32 {
    if placement.old() {
        ALLOC_WINDOW_OLD_LAB_OFFSET
    } else {
        ALLOC_WINDOW_LAB_OFFSET
    }
}

/// Candidate is the result on fit/identity; every miss is pre-effect.
///
/// For an old placement, returns the label the cons path reaches with the
/// new cell in `Rq(r.candidate)` and its child edges not yet barriered: the
/// caller binds it, takes the write barrier for both children, and joins
/// the other results.
#[must_use]
pub(crate) fn emit_concat(
    ops: &mut Assembler,
    context: u8,
    p: JitStringLayout,
    inputs: ConcatInputs,
    r: LabRegisters,
    placement: ConcatPlacement,
    slow: DynamicLabel,
) -> Option<DynamicLabel> {
    let ConcatInputs {
        values,
        input_strings,
        latin1_lengths,
        buffer_short_suffix,
        ..
    } = inputs;
    validate_inputs(r, &values);
    debug_assert_eq!(r.size, 11);
    debug_assert!(
        [r.buffer, r.candidate, r.end, r.scratch]
            .iter()
            .all(|v| ![10, 11].contains(v))
    );
    if let ConcatPlacement::Record(record) = placement {
        debug_assert!(
            ![r.buffer, r.candidate, r.end, r.scratch, 10, 11, context].contains(&record)
        );
        dynasm!(ops ; .arch x64 ; test Rq(record),Rq(record) ; jz >placed
            ; cmp BYTE [Rq(record)+JIT_SITE_DECISION_OFFSET as i32],TENURE ; je =>slow
            ; placed:);
    }
    let [a, b] = values;
    let latin = ops.new_dynamic_label();
    let flat = ops.new_dynamic_label();
    let cons = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    let empty_a = ops.new_dynamic_label();
    let empty_b = ops.new_dynamic_label();
    emit_value(ops, r.buffer, a);
    emit_value(ops, r.end, b);
    if input_strings != [true; 2] {
        emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    }
    for (register, proven_string) in [r.buffer, r.end].into_iter().zip(input_strings) {
        if !proven_string {
            dynasm!(ops ; .arch x64 ; test Rq(register),r11 ; jnz =>slow
                ; test Rq(register),Rq(register) ; jz =>slow
                ; cmp BYTE [Rq(register)],p.string_type_tag as i8 ; jne =>slow);
        }
    }
    if latin1_lengths[0] != 0 {
        dynasm!(ops ; .arch x64 ; mov Rd(r.scratch), i32::from(latin1_lengths[0]));
    } else {
        dynasm!(ops ; .arch x64
            ; mov Rd(r.scratch), [Rq(r.buffer) + p.string_len_byte as i32]
            ; test Rd(r.scratch), Rd(r.scratch) ; jz =>empty_a);
    }
    if latin1_lengths[1] != 0 {
        dynasm!(ops ; .arch x64 ; add Rd(r.scratch), i32::from(latin1_lengths[1]) ; jc =>slow);
    } else {
        dynasm!(ops ; .arch x64
            ; mov r11d, [Rq(r.end) + p.string_len_byte as i32]
            ; test r11d, r11d ; jz =>empty_b
            ; add Rd(r.scratch), r11d ; jc =>slow);
    }
    if buffer_short_suffix || latin1_lengths[1] != 0 {
        dynasm!(ops ; .arch x64
            ; cmp Rd(r.scratch), i32::from(p.short_concat_latin1) ; ja =>cons);
    }
    let latin_a = ops.new_dynamic_label();
    let wide_a = ops.new_dynamic_label();
    if latin1_lengths[0] == 0 {
        classify(ops, p, r.buffer, latin_a, wide_a, cons);
    }
    dynasm!(ops ; .arch x64 ; =>latin_a);
    if latin1_lengths[1] != 0 {
        dynasm!(ops ; .arch x64 ; jmp =>latin);
    } else {
        classify(ops, p, r.end, latin, flat, cons);
    }
    dynasm!(ops ; .arch x64 ; =>wide_a);
    if latin1_lengths[1] == 0 {
        classify(ops, p, r.end, flat, flat, cons);
    }
    dynasm!(ops ; .arch x64 ; =>flat
        ; cmp Rd(r.scratch),p.short_concat_flat as i32 ; ja =>cons);
    emit_flat(ops, context, p, inputs, r, placement, false, slow);
    dynasm!(ops ; .arch x64 ; jmp =>done ; =>latin
        ; cmp Rd(r.scratch),p.short_concat_latin1 as i32 ; ja =>cons);
    emit_flat(ops, context, p, inputs, r, placement, true, slow);
    dynasm!(ops ; .arch x64 ; jmp =>done ; =>cons);
    let count = latin1_lengths[1];
    if (count != 0 || buffer_short_suffix) && !placement.old() {
        let ordinary = ops.new_dynamic_label();
        let start_tail = ops.new_dynamic_label();
        if count == 0 {
            // Empty suffixes already returned through the identity edge.
            dynasm!(ops ; .arch x64
                ; mov r11d, [Rq(r.end) + p.string_len_byte as i32]
                ; cmp r11d, 4 ; ja =>ordinary
                ; cmp BYTE [Rq(r.end) + p.string_repr_byte as i32], p.seq_latin1_tag as i8
                ; jne =>ordinary);
        }
        dynasm!(ops ; .arch x64
            ; cmp BYTE [Rq(r.buffer) + p.string_repr_byte as i32], p.buffered_tag as i8
            ; jne =>start_tail);
        append_latin1_tail(ops, context, p, [a, b], count, r, placement, slow);
        dynasm!(ops ; .arch x64
            ; jmp =>done ; =>start_tail
            ; cmp BYTE [Rq(r.buffer) + p.cons_depth_byte as i32], p.latin1_tail_depth as i8
            ; jae =>slow ; =>ordinary);
    }
    // buffer and end still hold both strings on every edge to cons.
    dynasm!(ops ; .arch x64
        ; movzx r10d,BYTE [Rq(r.buffer)+p.cons_depth_byte as i32]
        ; movzx r11d,BYTE [Rq(r.end)+p.cons_depth_byte as i32]
        ; cmp r10d,r11d ; cmovb r10d,r11d ; inc r10d
        ; cmp r10d,i32::from(p.max_rope_depth) ; ja =>slow
        ; shl r10,32 ; or r10,Rq(r.scratch) ; movq xmm15,r10);
    emit_load_u64(ops, r.size, u64::from(p.pair_cell_bytes));
    initialize(ops, context, p, r, placement, p.cons_tag, slow);
    emit_value(ops, 10, a);
    dynasm!(ops ; .arch x64 ; mov [Rq(r.candidate)+p.cons_left_byte as i32],r10d);
    emit_value(ops, 10, b);
    dynasm!(ops ; .arch x64 ; mov [Rq(r.candidate)+p.cons_right_byte as i32],r10d);
    publish_probed(ops, r, placement);
    let old_cons = placement.old().then(|| ops.new_dynamic_label());
    let joined = old_cons.unwrap_or(done);
    dynasm!(ops ; .arch x64 ; jmp =>joined ; =>empty_a ; mov Rq(r.candidate),Rq(r.end)
        ; jmp =>done ; =>empty_b ; mov Rq(r.candidate),Rq(r.buffer) ; =>done);
    old_cons
}

/// Extend the latest version after reserving its fresh rope cell.
fn append_latin1_tail(
    ops: &mut Assembler,
    context: u8,
    p: JitStringLayout,
    [left, right]: [AllocationValue; 2],
    count: u8,
    r: LabRegisters,
    placement: ConcatPlacement,
    slow: DynamicLabel,
) {
    check_writable_tail(ops, p, r, count, slow);
    if count == 0 {
        emit_value(ops, 11, right);
        dynasm!(ops ; .arch x64 ; add r10d, [r11 + p.string_len_byte as i32]);
    } else {
        dynasm!(ops ; .arch x64 ; add r10d, i32::from(count));
    }
    dynasm!(ops ; .arch x64
        ; movzx r11d, BYTE [Rq(r.buffer) + p.cons_depth_byte as i32]
        ; shl r10d, 8 ; or r10d, r11d
        ; shl r10, 32 ; or r10, Rq(r.scratch) ; movq xmm15, r10);
    emit_load_u64(ops, r.size, u64::from(p.pair_cell_bytes));
    initialize(ops, context, p, r, placement, p.buffered_tag, slow);
    emit_value(ops, r.scratch, left);
    dynasm!(ops ; .arch x64
        ; mov r10, [Rq(r.scratch) + p.cons_left_byte as i32]
        ; mov [Rq(r.candidate) + p.cons_left_byte as i32], r10
        ; shr r10, 32 ; shr Rq(r.scratch), 32 ; shl Rq(r.scratch), 32
        ; add r10, Rq(r.scratch)
        ; movzx Rd(r.scratch), BYTE [Rq(r.candidate) + p.tail_len_byte as i32]);
    let data = p.string_body_size as i32;
    if count == 0 {
        emit_value(ops, r.buffer, right);
        dynasm!(ops ; .arch x64
            ; mov Rd(r.end), [Rq(r.buffer) + p.string_len_byte as i32]
            ; sub Rd(r.scratch), Rd(r.end)
            ; lea Rq(r.scratch), [r10 + Rq(r.scratch) + data]
            ; add Rq(r.buffer), data
            ; copy:
            ; mov r11b, [Rq(r.buffer)] ; mov [Rq(r.scratch)], r11b
            ; inc Rq(r.buffer) ; inc Rq(r.scratch)
            ; dec Rd(r.end) ; jnz <copy);
    } else {
        dynasm!(ops ; .arch x64 ; sub Rd(r.scratch), i32::from(count));
        emit_value(ops, 11, right);
        match count {
            1 => dynasm!(ops ; .arch x64 ; mov r11b, [r11 + data]
                ; mov [r10 + Rq(r.scratch) + data], r11b),
            2 => dynasm!(ops ; .arch x64 ; mov r11w, [r11 + data]
                ; mov [r10 + Rq(r.scratch) + data], r11w),
            3 => dynasm!(ops ; .arch x64 ; mov r11d, [r11 + data]
                ; mov [r10 + Rq(r.scratch) + data], r11w
                ; shr r11d, 16 ; mov [r10 + Rq(r.scratch) + (data + 2)], r11b),
            4 => dynasm!(ops ; .arch x64 ; mov r11d, [r11 + data]
                ; mov [r10 + Rq(r.scratch) + data], r11d),
            _ => unreachable!("Latin-1 packet width"),
        }
    }
    dynasm!(ops ; .arch x64
        ; mov r11b, [Rq(r.candidate) + p.tail_len_byte as i32]
        ; mov [r10 + p.tail_len_byte as i32], r11b);
    if count == 0 {
        publish(ops, context, r, placement);
    } else {
        publish_probed(ops, r, placement);
    }
}

fn check_writable_tail(
    ops: &mut Assembler,
    p: JitStringLayout,
    r: LabRegisters,
    count: u8,
    miss: DynamicLabel,
) {
    dynasm!(ops ; .arch x64 ; movzx r10d, BYTE [Rq(r.buffer) + p.tail_len_byte as i32]);
    if count == 0 {
        dynasm!(ops ; .arch x64
            ; add r11d, r10d
            ; cmp r11d, i32::from(p.latin1_tail_capacity) ; ja =>miss);
    } else {
        dynasm!(ops ; .arch x64 ; cmp r10d, i32::from(p.latin1_tail_capacity - count) ; ja =>miss);
    }
    dynasm!(ops ; .arch x64
        ; mov Rd(r.candidate), [Rq(r.buffer) + p.cons_right_byte as i32]
        ; mov r11, Rq(r.buffer) ; shr r11, 32 ; shl r11, 32
        ; add Rq(r.candidate), r11
        ; test BYTE [Rq(r.candidate) + JIT_HEADER_FLAGS_BYTE as i32], JIT_GC_YOUNG_FLAG as i8
        ; jz =>miss
        ; cmp r10b, [Rq(r.candidate) + p.tail_len_byte as i32] ; jne =>miss);
}

/// The optimizer proved the left wrapper private and the right input's
/// nonempty short Latin-1 representation. Publish lengths and reset hashes after the bytes.
pub(crate) fn emit_reuse_latin1_tail(
    ops: &mut Assembler,
    p: JitStringLayout,
    [left, right]: [AllocationValue; 2],
    count: u8,
    unit: Option<u8>,
    r: LabRegisters,
    miss: DynamicLabel,
) {
    debug_assert!(unit.is_none() || count == 1);
    emit_value(ops, r.buffer, left);
    dynasm!(ops ; .arch x64
        ; test BYTE [Rq(r.buffer) + JIT_HEADER_FLAGS_BYTE as i32], JIT_GC_YOUNG_FLAG as i8
        ; jz =>miss
        ; cmp DWORD [Rq(r.buffer) + p.atom_byte as i32], 0 ; jne =>miss);
    let flat = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    if count != 0 {
        dynasm!(ops ; .arch x64
            ; cmp BYTE [Rq(r.buffer) + p.string_repr_byte as i32], p.seq_latin1_tag as i8
            ; je =>flat);
    }
    dynasm!(ops ; .arch x64
        ; cmp BYTE [Rq(r.buffer) + p.string_repr_byte as i32], p.buffered_tag as i8
        ; jne =>miss);
    let data = p.string_body_size as i32;
    if count == 0 {
        emit_value(ops, 11, right);
        dynasm!(ops ; .arch x64 ; mov r11d, [r11 + p.string_len_byte as i32]);
        check_writable_tail(ops, p, r, count, miss);
        emit_value(ops, r.end, right);
        dynasm!(ops ; .arch x64
            ; mov r11d, [Rq(r.end) + p.string_len_byte as i32]
            ; mov Rd(r.scratch), [Rq(r.buffer) + p.string_len_byte as i32]
            ; add Rd(r.scratch), r11d ; jc =>miss
            ; lea r10, [Rq(r.candidate) + r10 + data]
            ; shl r11, 32 ; or r11, Rq(r.scratch) ; movq xmm15, r11
            ; add Rq(r.end), data ; shr r11, 32
            ; copy:
            ; mov Rb(r.scratch), [Rq(r.end)] ; mov [r10], Rb(r.scratch)
            ; inc Rq(r.end) ; inc r10 ; dec r11d ; jnz <copy
            ; movq r11, xmm15 ; mov r10, r11 ; shr r10, 32
            ; add r10b, [Rq(r.buffer) + p.tail_len_byte as i32]
            ; mov [Rq(r.candidate) + p.tail_len_byte as i32], r10b
            ; mov [Rq(r.buffer) + p.tail_len_byte as i32], r10b
            ; mov DWORD [Rq(r.buffer) + p.hash_byte as i32], 0
            ; mov [Rq(r.buffer) + p.string_len_byte as i32], r11d);
        return;
    }
    check_writable_tail(ops, p, r, count, miss);
    dynasm!(ops ; .arch x64
        ; mov Rd(r.scratch), [Rq(r.buffer) + p.string_len_byte as i32]
        ; add Rd(r.scratch), i32::from(count) ; jc =>miss);
    if let Some(unit) = unit {
        dynasm!(ops ; .arch x64 ; mov [Rq(r.candidate) + r10 + data], Rb(unit));
    } else {
        emit_value(ops, 11, right);
        match count {
            1 => dynasm!(ops ; .arch x64
                ; mov r11b, [r11 + data] ; mov [Rq(r.candidate) + r10 + data], r11b),
            2 => dynasm!(ops ; .arch x64
                ; mov r11w, [r11 + data] ; mov [Rq(r.candidate) + r10 + data], r11w),
            3 => {
                dynasm!(ops ; .arch x64 ; mov r11d, [r11 + data] ; mov [Rq(r.candidate) + r10 + data], r11w
                ; shr r11d, 16 ; mov [Rq(r.candidate) + r10 + (data + 2)], r11b)
            }
            4 => dynasm!(ops ; .arch x64
                ; mov r11d, [r11 + data] ; mov [Rq(r.candidate) + r10 + data], r11d),
            _ => unreachable!("Latin-1 packet width"),
        }
    }
    dynasm!(ops ; .arch x64
        ; add r10d, i32::from(count)
        ; mov [Rq(r.candidate) + p.tail_len_byte as i32], r10b
        ; mov [Rq(r.buffer) + p.tail_len_byte as i32], r10b
        ; mov [Rq(r.buffer) + p.string_len_byte as i32], Rq(r.scratch));
    dynasm!(ops ; .arch x64 ; jmp =>done ; =>flat);
    emit_reuse_flat_latin1(ops, p, right, count, unit, r, miss);
    dynasm!(ops ; .arch x64 ; =>done);
}

/// Append to an owned sequential string only inside the spare cell capacity.
fn emit_reuse_flat_latin1(
    ops: &mut Assembler,
    p: JitStringLayout,
    right: AllocationValue,
    count: u8,
    unit: Option<u8>,
    r: LabRegisters,
    miss: DynamicLabel,
) {
    let data = p.string_body_size as i32;
    dynasm!(ops ; .arch x64
        ; cmp BYTE [Rq(r.buffer) + p.private_tail_byte as i32], 0 ; je =>miss
        ; mov Rd(r.scratch), [Rq(r.buffer) + p.string_len_byte as i32]
        ; mov r11d, [Rq(r.buffer) + otter_vm::jit::JIT_HEADER_SIZE_BYTE as i32]
        ; sub r11d, data
        ; lea Rd(r.candidate), [Rq(r.scratch) + count as i32]
        ; cmp Rd(r.candidate), r11d ; ja =>miss
        ; lea Rq(r.scratch), [Rq(r.buffer) + Rq(r.scratch) + data]);
    if let Some(unit) = unit {
        dynasm!(ops ; .arch x64 ; mov [Rq(r.scratch)], Rb(unit));
    } else {
        emit_value(ops, 10, right);
        emit_copy_packet(ops, data, r.scratch, count);
    }
    dynasm!(ops ; .arch x64
        ; mov [Rq(r.buffer) + p.string_len_byte as i32], Rq(r.candidate));
}

fn classify(
    ops: &mut Assembler,
    p: JitStringLayout,
    source: u8,
    latin: DynamicLabel,
    wide: DynamicLabel,
    other: DynamicLabel,
) {
    dynasm!(ops ; .arch x64
        ; cmp BYTE [Rq(source)+p.string_repr_byte as i32],p.seq_latin1_tag as i8 ; je =>latin
        ; cmp BYTE [Rq(source)+p.string_repr_byte as i32],p.seq_flat_tag as i8 ; je =>wide
        ; jmp =>other);
}

/// Carve a sequential string from 2–4 packed bytes. Spare bytes in the
/// last word were zeroed by the packer and count as initialized padding.
pub(crate) fn emit_latin1_packet(
    ops: &mut Assembler,
    context: u8,
    p: JitStringLayout,
    packed: AllocationValue,
    count: u8,
    r: LabRegisters,
    slow: DynamicLabel,
) {
    debug_assert!((2..=4).contains(&count));
    let placement = YOUNG;
    let cell_bytes = (p.string_body_size + 4).next_multiple_of(otter_vm::jit::JIT_CELL_SIZE as u32);
    emit_load_u64(ops, r.size, u64::from(cell_bytes));
    dynasm!(ops ; .arch x64 ; mov r10d, i32::from(count));
    initialize_flat(ops, context, p, r, placement, p.seq_latin1_tag, slow);
    emit_value(ops, 10, packed);
    dynasm!(ops ; .arch x64 ; mov [Rq(r.candidate) + p.string_body_size as i32], r10d);
    publish_probed(ops, r, placement);
}

/// Copy bytes starting at `Rq(from)` into a young sequential Latin-1
/// string, returned in `Rq(r.candidate)`. The caller proved the source
/// range and a count in 2..=24. A full buffer misses before any write; no
/// path collects while the raw source address is live.
pub(crate) fn emit_substring_latin1(
    ops: &mut Assembler,
    context: u8,
    p: JitStringLayout,
    [from, count]: [u8; 2],
    r: LabRegisters,
    slow: DynamicLabel,
) {
    debug_assert_eq!(r.size, 11);
    let align = (otter_vm::jit::JIT_CELL_SIZE - 1) as i32;
    dynasm!(ops ; .arch x64
        ; lea Rd(r.size),[Rq(count)+p.string_body_size as i32+align]
        ; and Rd(r.size),!align
        ; mov r10d, Rd(count));
    initialize_flat(ops, context, p, r, YOUNG, p.seq_latin1_tag, slow);
    dynasm!(ops ; .arch x64
        ; mov r10, Rq(from)
        ; lea Rq(r.scratch),[Rq(r.candidate)+p.string_body_size as i32]
        ; mov r11d, Rd(count));
    emit_copy_bytes(ops, r.scratch);
    publish_probed(ops, r, YOUNG);
}

/// Fit an in-range, nonempty view of the sequential parent in `r.buffer`.
/// Marking keeps the runtime's allocating and barrier path.
pub(crate) fn emit_latin1_view(
    ops: &mut Assembler,
    context: u8,
    p: JitStringLayout,
    [start, count]: [u8; 2],
    r: LabRegisters,
    slow: DynamicLabel,
) {
    debug_assert_eq!(p.sliced_start_byte, p.sliced_parent_byte + 4);
    let cell_bytes =
        (p.sliced_start_byte + 4).next_multiple_of(otter_vm::jit::JIT_CELL_SIZE as u32);
    dynasm!(ops ; .arch x64
        ; mov r10, [Rq(context) + crate::entry::THREAD_OFFSET as i32]
        ; mov r10, [r10 + crate::entry::VM_THREAD_MARKING_FLAG_CELL_OFFSET as i32]
        ; test r10, r10 ; jz =>slow
        ; cmp BYTE [r10], 0 ; jne =>slow
        ; mov r10d, Rd(r.buffer) ; mov r11, Rq(start) ; shl r11, 32
        ; or r10, r11 ; movq xmm15, r10);
    emit_load_u64(ops, r.size, u64::from(cell_bytes));
    dynasm!(ops ; .arch x64 ; mov r10d, Rd(count));
    initialize_flat(ops, context, p, r, YOUNG, p.sliced_latin1_tag, slow);
    dynasm!(ops ; .arch x64
        ; movq r10, xmm15 ; mov [Rq(r.candidate) + p.sliced_parent_byte as i32], r10);
    publish_probed(ops, r, YOUNG);
}

/// Carve a cell with the length and depth saved in the low and high words
/// of xmm15. Initialize its header and padding before publication.
fn initialize(
    ops: &mut Assembler,
    context: u8,
    p: JitStringLayout,
    r: LabRegisters,
    placement: ConcatPlacement,
    kind: u8,
    slow: DynamicLabel,
) {
    debug_assert!(kind == p.cons_tag || kind == p.buffered_tag);
    emit_bump_probe_in(ops, context, lab_offset(placement), r, slow);
    initialize_header(ops, p, r, placement);
    // The zero-extended length also initializes the hash.
    dynasm!(ops ; .arch x64 ; movq r10,xmm15 ; mov Rd(r.scratch),r10d
        ; mov [Rq(r.candidate)+p.string_len_byte as i32],Rq(r.scratch)
        ; shr r10,32 ; shl r10d,8 ; or r10d,i32::from(kind)
        ; mov DWORD [Rq(r.candidate)+p.string_repr_byte as i32],r10d);
}

/// The zero-extended length is in r10, which the probe preserves.
fn initialize_flat(
    ops: &mut Assembler,
    context: u8,
    p: JitStringLayout,
    r: LabRegisters,
    placement: ConcatPlacement,
    kind: u8,
    slow: DynamicLabel,
) {
    // The rounded cell always has a word after length/hash. Clearing that
    // last word in initialize_header cannot overlap the length store.
    debug_assert!(
        p.string_body_size
            .next_multiple_of(otter_vm::jit::JIT_CELL_SIZE as u32)
            >= p.string_len_byte + 16
    );
    emit_bump_probe_in(ops, context, lab_offset(placement), r, slow);
    dynasm!(ops ; .arch x64 ; mov [Rq(r.candidate)+p.string_len_byte as i32],r10);
    initialize_header(ops, p, r, placement);
    dynasm!(ops ; .arch x64
        ; mov DWORD [Rq(r.candidate)+p.string_repr_byte as i32],i32::from(kind));
}

/// Initialize the fixed header and last word before the representation
/// and payload. The probed end already points just past the cell.
fn initialize_header(
    ops: &mut Assembler,
    p: JitStringLayout,
    r: LabRegisters,
    placement: ConcatPlacement,
) {
    dynasm!(ops ; .arch x64 ; mov QWORD [Rq(r.end)-8],0);
    emit_load_u64(ops, 10, placement.header_word(p.young_header_word));
    super::emit_merge_birth_mask(ops, r.buffer, placement.old());
    dynasm!(ops ; .arch x64 ; mov [Rq(r.candidate)],r10
        ; mov [Rq(r.candidate)+otter_vm::jit::JIT_HEADER_SIZE_BYTE as i32],Rd(r.size));
    emit_load_u64(ops, 10, p.map_atom_word);
    dynasm!(ops ; .arch x64 ; mov [Rq(r.candidate)+8],r10);
}

fn publish(ops: &mut Assembler, context: u8, r: LabRegisters, placement: ConcatPlacement) {
    // The cell's size is its header's.
    dynasm!(ops ; .arch x64 ; mov Rq(r.buffer),[Rq(context)+lab_offset(placement) as i32]
        ; mov r10d,[Rq(r.candidate)+otter_vm::jit::JIT_HEADER_SIZE_BYTE as i32]
        ; lea Rq(r.end),[Rq(r.candidate)+r10]);
    publish_probed(ops, r, placement);
}

fn publish_probed(ops: &mut Assembler, r: LabRegisters, placement: ConcatPlacement) {
    emit_publish(ops, r);
    // A tracked birth counts toward the site's survival ratio.
    match placement {
        ConcatPlacement::Site(site) if site.mode == JitSiteMode::Track => {
            emit_load_u64(ops, 10, site.record);
            dynasm!(ops ; .arch x64 ; add DWORD [r10+JIT_SITE_CREATED_OFFSET as i32],1);
        }
        ConcatPlacement::Site(_) => {}
        ConcatPlacement::Record(record) => {
            dynasm!(ops ; .arch x64 ; test Rq(record),Rq(record) ; jz >counted
                ; test BYTE [Rq(record)+JIT_SITE_DECISION_OFFSET as i32],JIT_SITE_DECIDED_BIT as i8
                ; jnz >counted
                ; movzx r10d,WORD [Rq(record)+SITE_ID_OFFSET]
                ; mov WORD [Rq(r.candidate)+HEADER_SITE_BYTES],r10w
                ; add DWORD [Rq(record)+JIT_SITE_CREATED_OFFSET as i32],1
                ; counted:);
        }
    }
}

/// A sequential result of the summed length in `Rd(r.scratch)`: Latin-1
/// when both sides are, else WTF-16.
fn emit_flat(
    ops: &mut Assembler,
    context: u8,
    p: JitStringLayout,
    inputs: ConcatInputs,
    r: LabRegisters,
    placement: ConcatPlacement,
    latin: bool,
    slow: DynamicLabel,
) {
    debug_assert!(p.short_concat_latin1 <= 24 && p.short_concat_flat <= 12);
    // Cell size: the fixed part and the units, rounded up to a cell.
    let align = (otter_vm::jit::JIT_CELL_SIZE - 1) as i32;
    let reserve = latin && inputs.reserve_private_tail && !placement.old();
    let slack = if reserve { 8 } else { 0 };
    if latin {
        dynasm!(ops ; .arch x64 ; lea Rd(r.size),[Rq(r.scratch)+p.string_body_size as i32+align+slack]);
    } else {
        dynasm!(ops ; .arch x64
            ; lea Rd(r.size),[Rq(r.scratch)+Rq(r.scratch)+p.string_body_size as i32+align]);
    }
    dynasm!(ops ; .arch x64 ; and Rd(r.size),!align);
    let tag = if latin {
        p.seq_latin1_tag
    } else {
        p.seq_flat_tag
    };
    dynasm!(ops ; .arch x64 ; mov r10d,Rd(r.scratch));
    initialize_flat(ops, context, p, r, placement, tag, slow);
    if reserve {
        dynasm!(ops ; .arch x64
            ; mov r10d,[Rq(r.candidate)+p.string_len_byte as i32]
            ; mov QWORD [Rq(r.candidate)+r10+p.string_body_size as i32],0
            ; mov BYTE [Rq(r.candidate)+p.private_tail_byte as i32],1);
    }
    let data = p.string_body_size as i32;
    dynasm!(ops ; .arch x64 ; lea Rq(r.scratch),[Rq(r.candidate)+data]);
    for (input, count) in inputs.values.into_iter().zip(inputs.latin1_lengths) {
        emit_value(ops, 10, input);
        if count != 0 {
            if latin {
                emit_copy_packet(ops, data, r.scratch, count);
            } else {
                for offset in 0..i32::from(count) {
                    dynasm!(ops ; .arch x64 ; movzx r11d,BYTE [r10+data+offset]
                        ; mov [Rq(r.scratch)+(2*offset)],r11w);
                }
                dynasm!(ops ; .arch x64 ; add Rq(r.scratch),2*i32::from(count));
            }
            continue;
        }
        dynasm!(ops ; .arch x64 ; mov r11d,[r10+p.string_len_byte as i32]);
        if latin {
            dynasm!(ops ; .arch x64 ; add r10,data);
            emit_copy_bytes(ops, r.scratch);
        } else {
            let wide = ops.new_dynamic_label();
            let next = ops.new_dynamic_label();
            dynasm!(ops ; .arch x64
                ; cmp BYTE [r10+p.string_repr_byte as i32],p.seq_flat_tag as i8
                ; lea r10,[r10+data] ; je =>wide);
            emit_widen_latin1(ops, r.scratch, r.end);
            dynasm!(ops ; .arch x64 ; jmp =>next ; =>wide ; add r11d,r11d);
            emit_copy_bytes(ops, r.scratch);
            dynasm!(ops ; .arch x64 ; =>next);
        }
    }
    publish_probed(ops, r, placement);
}

fn emit_copy_packet(ops: &mut Assembler, data: i32, dest: u8, count: u8) {
    match count {
        1 => dynasm!(ops ; .arch x64 ; mov r11b,[r10+data] ; mov [Rq(dest)],r11b),
        2 => dynasm!(ops ; .arch x64 ; mov r11w,[r10+data] ; mov [Rq(dest)],r11w),
        3 => dynasm!(ops ; .arch x64 ; mov r11w,[r10+data] ; mov [Rq(dest)],r11w
            ; mov r11b,[r10+data+2] ; mov [Rq(dest)+2],r11b),
        4 => dynasm!(ops ; .arch x64 ; mov r11d,[r10+data] ; mov [Rq(dest)],r11d),
        _ => unreachable!("Latin-1 packet width"),
    }
    dynasm!(ops ; .arch x64 ; add Rq(dest),i32::from(count));
}

/// Copy up to 24 bytes from r10 to the fresh payload and advance its cursor.
/// The first and last windows can overlap and agree byte for byte.
fn emit_copy_bytes(ops: &mut Assembler, dest: u8) {
    dynasm!(ops ; .arch x64
        ; cmp r11d,8 ; jae >block
        ; cmp r11d,4 ; jae >words
        ; cmp r11d,2 ; jae >halves
        ; test r11d,r11d ; jz >done
        ; mov r10b,[r10] ; mov [Rq(dest)],r10b ; jmp >advance
        ; halves:
        ; cmp r11d,2 ; je >two
        ; mov r11w,[r10] ; mov [Rq(dest)],r11w
        ; mov r10b,[r10+2] ; mov [Rq(dest)+2],r10b
        ; add Rq(dest),3 ; jmp >done
        ; two:
        ; mov r10w,[r10] ; mov [Rq(dest)],r10w ; jmp >advance
        ; words:
        ; movd xmm15,[r10] ; movd [Rq(dest)],xmm15
        ; mov r10d,[r10+r11-4] ; mov [Rq(dest)+r11-4],r10d ; jmp >advance
        ; block:
        ; cmp r11d,16 ; jae >quad
        ; movq xmm15,[r10] ; movq [Rq(dest)],xmm15 ; jmp >last
        ; quad:
        ; movdqu xmm15,[r10] ; movdqu [Rq(dest)],xmm15
        ; last:
        ; mov r10,[r10+r11-8] ; mov [Rq(dest)+r11-8],r10
        ; advance:
        ; add Rq(dest),r11
        ; done:);
}

/// Widen up to twelve Latin-1 units into the fresh WTF-16 payload.
fn emit_widen_latin1(ops: &mut Assembler, dest: u8, end: u8) {
    dynasm!(ops ; .arch x64
        ; cmp r11d,8 ; jb >tail
        ; movq xmm15,[r10] ; punpcklbw xmm15,xmm15 ; psrlw xmm15,8
        ; movdqu [Rq(dest)],xmm15
        ; add r10,8 ; add Rq(dest),16 ; sub r11d,8
        ; tail:
        ; test r11d,r11d ; jz >done
        ; movq xmm15,Rq(end)
        ; widen:
        ; movzx Rd(end),BYTE [r10] ; mov [Rq(dest)],Rw(end)
        ; inc r10 ; add Rq(dest),2 ; dec r11d ; jnz <widen
        ; movq Rq(end),xmm15
        ; done:);
}
