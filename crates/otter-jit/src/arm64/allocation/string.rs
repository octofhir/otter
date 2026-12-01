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

use super::{emit_bump_probe_in, emit_value, validate_inputs};
use crate::allocation::{AllocationValue, ConcatInputs, ConcatPlacement, LabRegisters};
use crate::entry::{ALLOC_WINDOW_LAB_OFFSET, ALLOC_WINDOW_OLD_LAB_OFFSET};
use crate::template::arm64::values::emit_load_u64;
use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, aarch64::Assembler, dynasm};
use otter_vm::jit::{
    JIT_GC_YOUNG_FLAG, JIT_HEADER_FLAGS_BYTE, JIT_HEADER_SITE_BYTES, JIT_SITE_CREATED_OFFSET,
    JIT_SITE_DECIDED_BIT, JIT_SITE_DECISION_OFFSET, JIT_SITE_ID_OFFSET, JitSiteMode,
    JitStringLayout,
};

const TENURE: u32 = otter_vm::jit::JIT_SITE_TENURE as u32;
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
/// new cell in `X(r.candidate)` and its child edges not yet barriered: the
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
    debug_assert_eq!(r.size, 17);
    debug_assert!(
        [r.buffer, r.candidate, r.end, r.scratch]
            .iter()
            .all(|v| ![16, 17].contains(v))
    );
    if let ConcatPlacement::Record(record) = placement {
        debug_assert!(
            ![r.buffer, r.candidate, r.end, r.scratch, 16, 17, context].contains(&record)
        );
        dynasm!(ops ; .arch aarch64 ; cbz X(record), >placed
            ; ldrb w17, [X(record), JIT_SITE_DECISION_OFFSET]
            ; cmp w17, TENURE ; b.eq =>slow ; placed:);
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
    for (register, proven_string) in [r.buffer, r.end].into_iter().zip(input_strings) {
        if !proven_string {
            dynasm!(ops ; .arch aarch64 ; tst X(register), #0xfffe_0000_0000_0007 ; b.ne =>slow
                ; cbz X(register),=>slow ; ldrb w17,[X(register)]
                ; cmp WSP(17),p.string_type_tag as u32 ; b.ne =>slow);
        }
    }
    if latin1_lengths[0] != 0 {
        dynasm!(ops ; .arch aarch64 ; mov W(r.scratch), u32::from(latin1_lengths[0]));
    } else {
        dynasm!(ops ; .arch aarch64
            ; ldr W(r.scratch), [X(r.buffer), p.string_len_byte] ; cbz W(r.scratch), =>empty_a);
    }
    if latin1_lengths[1] != 0 {
        dynasm!(ops ; .arch aarch64 ; adds W(r.scratch), WSP(r.scratch), u32::from(latin1_lengths[1]) ; b.cs =>slow);
    } else {
        dynasm!(ops ; .arch aarch64
            ; ldr w17, [X(r.end), p.string_len_byte] ; cbz w17, =>empty_b
            ; adds W(r.scratch), W(r.scratch), w17 ; b.cs =>slow);
    }
    if buffer_short_suffix || latin1_lengths[1] != 0 {
        dynasm!(ops ; .arch aarch64
            ; cmp WSP(r.scratch), u32::from(p.short_concat_latin1) ; b.hi =>cons);
    }
    let latin_a = ops.new_dynamic_label();
    let wide_a = ops.new_dynamic_label();
    if latin1_lengths[0] == 0 {
        classify(ops, p, r.buffer, latin_a, wide_a, cons);
    }
    dynasm!(ops ; .arch aarch64 ; =>latin_a);
    if latin1_lengths[1] != 0 {
        dynasm!(ops ; .arch aarch64 ; b =>latin);
    } else {
        classify(ops, p, r.end, latin, flat, cons);
    }
    dynasm!(ops ; .arch aarch64 ; =>wide_a);
    if latin1_lengths[1] == 0 {
        classify(ops, p, r.end, flat, flat, cons);
    }
    dynasm!(ops ; .arch aarch64 ; =>flat
        ; cmp WSP(r.scratch),p.short_concat_flat as u32 ; b.hi =>cons);
    emit_flat(ops, context, p, inputs, r, placement, false, slow);
    dynasm!(ops ; .arch aarch64 ; b =>done ; =>latin
        ; cmp WSP(r.scratch),p.short_concat_latin1 as u32 ; b.hi =>cons);
    emit_flat(ops, context, p, inputs, r, placement, true, slow);
    dynasm!(ops ; .arch aarch64 ; b =>done ; =>cons);
    let count = latin1_lengths[1];
    if (count != 0 || buffer_short_suffix) && !placement.old() {
        let ordinary = ops.new_dynamic_label();
        let start_tail = ops.new_dynamic_label();
        if count == 0 {
            // The empty identities already ran. Refuse before acquiring
            // the tail unless the suffix is a complete one- to four-byte leaf.
            dynasm!(ops ; .arch aarch64
                ; ldr w17, [X(r.end), p.string_len_byte] ; cmp w17, #4 ; b.hi =>ordinary
                ; ldrb w16, [X(r.end), p.string_repr_byte]
                ; cmp w16, u32::from(p.seq_latin1_tag) ; b.ne =>ordinary);
        }
        dynasm!(ops ; .arch aarch64
            ; ldrb w16, [X(r.buffer), p.string_repr_byte]
            ; cmp w16, u32::from(p.buffered_tag) ; b.ne =>start_tail);
        append_latin1_tail(ops, context, p, [a, b], count, r, placement, slow);
        dynasm!(ops ; .arch aarch64
            ; b =>done ; =>start_tail
            ; ldrb w16, [X(r.buffer), p.cons_depth_byte]
            ; cmp w16, u32::from(p.latin1_tail_depth) ; b.lo =>ordinary
            ; b =>slow ; =>ordinary);
    }
    // buffer and end still hold both strings on every edge to cons.
    dynasm!(ops ; .arch aarch64
        ; ldrb w16,[X(r.buffer),p.cons_depth_byte]
        ; ldrb w17,[X(r.end),p.cons_depth_byte]
        ; cmp w16,w17 ; csel w16,w16,w17,hs ; add w16,w16,1
        ; cmp w16,u32::from(p.max_rope_depth) ; b.hi =>slow
        ; orr x16,X(r.scratch),x16,lsl #32 ; fmov d31,x16);
    emit_load_u64(ops, r.size, u64::from(p.pair_cell_bytes));
    initialize(ops, context, p, r, placement, p.cons_tag, slow);
    emit_value(ops, 16, a);
    emit_value(ops, 17, b);
    dynasm!(ops ; .arch aarch64 ; stp w16,w17,[X(r.candidate),p.cons_left_byte as i32]);
    publish_probed(ops, r, placement);
    let old_cons = placement.old().then(|| ops.new_dynamic_label());
    let joined = old_cons.unwrap_or(done);
    dynasm!(ops ; .arch aarch64 ; b =>joined ; =>empty_a ; mov X(r.candidate),X(r.end)
        ; b =>done ; =>empty_b ; mov X(r.candidate),X(r.buffer) ; =>done);
    old_cons
}

/// Extend the latest version of a tail after reserving the entire result.
/// The created rope keeps the prefix, slab and its own visible length.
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
        emit_value(ops, 17, right);
        dynasm!(ops ; .arch aarch64 ; ldr w17, [x17, p.string_len_byte] ; add w16, w16, w17);
    } else {
        dynasm!(ops ; .arch aarch64 ; add w16, w16, u32::from(count));
    }
    dynasm!(ops ; .arch aarch64
        ; ldrb w17, [X(r.buffer), p.cons_depth_byte]
        ; orr w16, w17, w16, lsl #8
        ; orr x16, X(r.scratch), x16, lsl #32 ; fmov d31, x16);
    emit_load_u64(ops, r.size, u64::from(p.pair_cell_bytes));
    initialize(ops, context, p, r, placement, p.buffered_tag, slow);
    emit_value(ops, r.scratch, left);
    dynasm!(ops ; .arch aarch64
        ; ldp w16, w17, [X(r.scratch), p.cons_left_byte as i32]
        ; stp w16, w17, [X(r.candidate), p.cons_left_byte as i32]
        ; and XSP(r.scratch), X(r.scratch), #0xffff_ffff_0000_0000
        ; add x17, x17, X(r.scratch)
        ; ldrb W(r.scratch), [X(r.candidate), p.tail_len_byte]);
    if count == 0 {
        emit_value(ops, r.buffer, right);
        dynasm!(ops ; .arch aarch64
            ; ldr W(r.end), [X(r.buffer), p.string_len_byte]
            ; sub W(r.scratch), W(r.scratch), W(r.end)
            ; add X(r.scratch), x17, X(r.scratch)
            ; add XSP(r.scratch), XSP(r.scratch), p.string_body_size
            ; add XSP(r.buffer), XSP(r.buffer), p.string_body_size
            ; copy:
            ; ldrb w16, [X(r.buffer)], #1 ; strb w16, [X(r.scratch)], #1
            ; subs W(r.end), WSP(r.end), #1 ; b.ne <copy);
    } else {
        dynasm!(ops ; .arch aarch64
            ; sub WSP(r.scratch), WSP(r.scratch), u32::from(count)
            ; add X(r.scratch), x17, X(r.scratch));
        emit_value(ops, 16, right);
        match count {
            1 => dynasm!(ops ; .arch aarch64 ; ldrb w16, [x16, p.string_body_size]
                ; strb w16, [X(r.scratch), p.string_body_size]),
            2 => dynasm!(ops ; .arch aarch64 ; ldrh w16, [x16, p.string_body_size]
                ; strh w16, [X(r.scratch), p.string_body_size]),
            3 => dynasm!(ops ; .arch aarch64 ; ldr w16, [x16, p.string_body_size]
                ; strh w16, [X(r.scratch), p.string_body_size]
                ; lsr w16, w16, #16 ; strb w16, [X(r.scratch), p.string_body_size + 2]),
            4 => dynasm!(ops ; .arch aarch64 ; ldr w16, [x16, p.string_body_size]
                ; str w16, [X(r.scratch), p.string_body_size]),
            _ => unreachable!("Latin-1 packet width"),
        }
    }
    dynasm!(ops ; .arch aarch64
        ; ldrb w16, [X(r.candidate), p.tail_len_byte]
        ; strb w16, [x17, p.tail_len_byte]);
    if count == 0 {
        publish(ops, context, r, placement);
    } else {
        publish_probed(ops, r, placement);
    }
}

/// Leave a writable young tail in candidate and its written length in w16.
fn check_writable_tail(
    ops: &mut Assembler,
    p: JitStringLayout,
    r: LabRegisters,
    count: u8,
    miss: DynamicLabel,
) {
    dynasm!(ops ; .arch aarch64 ; ldrb w16, [X(r.buffer), p.tail_len_byte]);
    if count == 0 {
        dynasm!(ops ; .arch aarch64
            ; add W(r.candidate), w16, w17
            ; cmp WSP(r.candidate), u32::from(p.latin1_tail_capacity) ; b.hi =>miss);
    } else {
        dynasm!(ops ; .arch aarch64 ; cmp w16, u32::from(p.latin1_tail_capacity - count) ; b.hi =>miss);
    }
    dynasm!(ops ; .arch aarch64
        ; ldr W(r.candidate), [X(r.buffer), p.cons_right_byte]
        ; and XSP(r.end), X(r.buffer), #0xffff_ffff_0000_0000
        ; add X(r.candidate), X(r.candidate), X(r.end)
        ; ldrb w17, [X(r.candidate), JIT_HEADER_FLAGS_BYTE]
        ; tst w17, u32::from(JIT_GC_YOUNG_FLAG) ; b.eq =>miss
        ; ldrb w17, [X(r.candidate), p.tail_len_byte]
        ; cmp w16, w17 ; b.ne =>miss);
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
    dynasm!(ops ; .arch aarch64
        ; ldrb w16, [X(r.buffer), JIT_HEADER_FLAGS_BYTE]
        ; tst w16, u32::from(JIT_GC_YOUNG_FLAG) ; b.eq =>miss
        ; ldr w16, [X(r.buffer), p.atom_byte] ; cbnz w16, =>miss
        ; ldrb w16, [X(r.buffer), p.string_repr_byte]);
    let flat = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    if count != 0 {
        dynasm!(ops ; .arch aarch64 ; cmp w16, u32::from(p.seq_latin1_tag) ; b.eq =>flat);
    }
    dynasm!(ops ; .arch aarch64 ; cmp w16, u32::from(p.buffered_tag) ; b.ne =>miss);
    if count == 0 {
        emit_value(ops, 17, right);
        dynasm!(ops ; .arch aarch64 ; ldr w17, [x17, p.string_len_byte]);
        check_writable_tail(ops, p, r, count, miss);
        emit_value(ops, r.end, right);
        dynasm!(ops ; .arch aarch64
            ; ldr w17, [X(r.end), p.string_len_byte]
            ; ldr W(r.scratch), [X(r.buffer), p.string_len_byte]
            ; adds W(r.scratch), W(r.scratch), w17 ; b.cs =>miss
            ; orr x17, X(r.scratch), x17, lsl #32 ; fmov d31, x17
            ; add XSP(r.scratch), XSP(r.candidate), p.string_body_size
            ; add X(r.scratch), X(r.scratch), x16
            ; add XSP(r.end), XSP(r.end), p.string_body_size
            ; lsr x17, x17, #32
            ; copy:
            ; ldrb w16, [X(r.end)], #1 ; strb w16, [X(r.scratch)], #1
            ; subs w17, w17, #1 ; b.ne <copy
            ; fmov x17, d31 ; lsr x16, x17, #32
            ; ldrb W(r.scratch), [X(r.buffer), p.tail_len_byte]
            ; add w16, w16, W(r.scratch)
            ; strb w16, [X(r.candidate), p.tail_len_byte]
            ; strb w16, [X(r.buffer), p.tail_len_byte]
            ; str wzr, [X(r.buffer), p.hash_byte]
            ; str w17, [X(r.buffer), p.string_len_byte]);
        return;
    }
    check_writable_tail(ops, p, r, count, miss);
    dynasm!(ops ; .arch aarch64
        ; ldr W(r.scratch), [X(r.buffer), p.string_len_byte]
        ; adds W(r.scratch), WSP(r.scratch), u32::from(count) ; b.cs =>miss
        ; add XSP(r.end), XSP(r.candidate), p.string_body_size
        ; add X(r.end), X(r.end), x16);
    if let Some(unit) = unit {
        dynasm!(ops ; .arch aarch64 ; strb W(unit), [X(r.end)]);
    } else {
        emit_value(ops, 17, right);
        match count {
            1 => dynasm!(ops ; .arch aarch64
                ; ldrb w17, [x17, p.string_body_size] ; strb w17, [X(r.end)]),
            2 => dynasm!(ops ; .arch aarch64
                ; ldrh w17, [x17, p.string_body_size] ; strh w17, [X(r.end)]),
            3 => dynasm!(ops ; .arch aarch64
                ; ldr w17, [x17, p.string_body_size]
                ; strh w17, [X(r.end)] ; lsr w17, w17, #16 ; strb w17, [X(r.end), #2]),
            4 => dynasm!(ops ; .arch aarch64
                ; ldr w17, [x17, p.string_body_size] ; str w17, [X(r.end)]),
            _ => unreachable!("Latin-1 packet width"),
        }
    }
    dynasm!(ops ; .arch aarch64
        ; add w16, w16, u32::from(count)
        ; strb w16, [X(r.candidate), p.tail_len_byte]
        ; strb w16, [X(r.buffer), p.tail_len_byte]
        ; str X(r.scratch), [X(r.buffer), p.string_len_byte]);
    dynasm!(ops ; .arch aarch64 ; b =>done ; =>flat);
    emit_reuse_flat_latin1(ops, p, right, count, unit, r, miss);
    dynasm!(ops ; .arch aarch64 ; =>done);
}

/// Append to an owned flat candidate's reserved tail. Its public layout
/// stays sequential, and atomized or promoted cells keep immutable storage.
fn emit_reuse_flat_latin1(
    ops: &mut Assembler,
    p: JitStringLayout,
    right: AllocationValue,
    count: u8,
    unit: Option<u8>,
    r: LabRegisters,
    miss: DynamicLabel,
) {
    dynasm!(ops ; .arch aarch64
        ; ldrb w16, [X(r.buffer), p.private_tail_byte] ; cbz w16, =>miss
        ; ldr W(r.scratch), [X(r.buffer), p.string_len_byte]
        ; ldr w16, [X(r.buffer), otter_vm::jit::JIT_HEADER_SIZE_BYTE]
        ; sub w16, w16, p.string_body_size
        ; add WSP(r.candidate), WSP(r.scratch), u32::from(count)
        ; cmp W(r.candidate), w16 ; b.hi =>miss
        ; add X(r.scratch), X(r.buffer), X(r.scratch)
        ; add XSP(r.scratch), XSP(r.scratch), p.string_body_size);
    if let Some(unit) = unit {
        dynasm!(ops ; .arch aarch64 ; strb W(unit), [X(r.scratch)]);
    } else {
        emit_value(ops, 16, right);
        emit_copy_packet(ops, p, r.scratch, count);
    }
    dynasm!(ops ; .arch aarch64
        ; str X(r.candidate), [X(r.buffer), p.string_len_byte]);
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
    dynasm!(ops ; .arch aarch64 ; movz w16, u32::from(count));
    initialize_flat(ops, context, p, r, placement, p.seq_latin1_tag, slow);
    emit_value(ops, 16, packed);
    dynasm!(ops ; .arch aarch64 ; str w16, [X(r.candidate), p.string_body_size]);
    publish_probed(ops, r, placement);
}

/// Copy bytes starting at `X(from)` into a young sequential Latin-1
/// string, returned in `X(r.candidate)`. The caller proved the source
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
    debug_assert_eq!(r.size, 17);
    let align = otter_gc_cell_mask();
    dynasm!(ops ; .arch aarch64
        ; add WSP(r.size), WSP(count), p.string_body_size + align
        ; and WSP(r.size), W(r.size), !align
        ; mov w16, W(count));
    initialize_flat(ops, context, p, r, YOUNG, p.seq_latin1_tag, slow);
    dynasm!(ops ; .arch aarch64
        ; mov x16, X(from)
        ; add XSP(r.scratch), XSP(r.candidate), p.string_body_size
        ; mov w17, W(count));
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
    dynasm!(ops ; .arch aarch64
        ; ldr x16, [X(context), crate::entry::THREAD_OFFSET]
        ; ldr x16, [x16, crate::entry::VM_THREAD_MARKING_FLAG_CELL_OFFSET]
        ; cbz x16, =>slow
        ; ldrb w16, [x16] ; cbnz w16, =>slow
        ; mov w16, W(r.buffer) ; orr x16, x16, X(start), lsl #32
        ; fmov d31, x16);
    emit_load_u64(ops, r.size, u64::from(cell_bytes));
    dynasm!(ops ; .arch aarch64 ; mov w16, W(count));
    initialize_flat(ops, context, p, r, YOUNG, p.sliced_latin1_tag, slow);
    dynasm!(ops ; .arch aarch64
        ; fmov x16, d31 ; stur x16, [X(r.candidate), p.sliced_parent_byte as i32]);
    publish_probed(ops, r, YOUNG);
}

fn classify(
    ops: &mut Assembler,
    p: JitStringLayout,
    source: u8,
    latin: DynamicLabel,
    wide: DynamicLabel,
    other: DynamicLabel,
) {
    dynasm!(ops ; .arch aarch64 ; ldrb w17,[X(source),p.string_repr_byte]
        ; cmp WSP(17),p.seq_latin1_tag as u32 ; b.eq =>latin
        ; cmp WSP(17),p.seq_flat_tag as u32 ; b.eq =>wide ; b =>other);
}
/// Carve a cell of `X(r.size)` bytes and write its fixed part: the sized
/// header, the map and a zero atom, the summed length and a zero hash, and
/// `kind` with its validated depth. FP scratch holds the summed length in
/// the low word and the cons depth in the high word. Zero the last word so trailing
/// padding is initialized before any payload byte lands.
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
    dynasm!(ops ; .arch aarch64 ; fmov x16,d31 ; mov W(r.scratch),w16
        ; str X(r.scratch),[X(r.candidate),p.string_len_byte]
        ; lsr x16,x16,#32 ; lsl w16,w16,#8
        ; add w16,w16,u32::from(kind)
        ; str w16,[X(r.candidate),p.string_repr_byte]);
}

/// The zero-extended length is in x16, which the probe preserves.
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
    dynasm!(ops ; .arch aarch64 ; str x16,[X(r.candidate),p.string_len_byte]);
    initialize_header(ops, p, r, placement);
    dynasm!(ops ; .arch aarch64 ; movz w16,u32::from(kind)
        ; str w16,[X(r.candidate),p.string_repr_byte]);
}

/// Initialize the fixed header and last word before the representation
/// and payload. The probed end already points just past the cell.
fn initialize_header(
    ops: &mut Assembler,
    p: JitStringLayout,
    r: LabRegisters,
    placement: ConcatPlacement,
) {
    dynasm!(ops ; .arch aarch64 ; stur xzr, [X(r.end), -8]);
    emit_load_u64(ops, 16, placement.header_word(p.young_header_word));
    dynasm!(ops ; .arch aarch64 ; orr x16, x16, X(r.size), lsl u32::from(p.cell_size_shift));
    super::emit_merge_birth_mask(ops, r.buffer, placement.old());
    dynasm!(ops ; .arch aarch64 ; str x16,[X(r.candidate)]);
    emit_load_u64(ops, 16, p.map_atom_word);
    dynasm!(ops ; .arch aarch64 ; str x16,[X(r.candidate),8]);
}

fn publish(ops: &mut Assembler, context: u8, r: LabRegisters, placement: ConcatPlacement) {
    // The cell's size is its header's.
    dynasm!(ops ; .arch aarch64 ; ldr X(r.buffer),[X(context),lab_offset(placement)]
        ; ldr w16,[X(r.candidate), otter_vm::jit::JIT_HEADER_SIZE_BYTE]
        ; add X(r.end),X(r.candidate),x16);
    publish_probed(ops, r, placement);
}

fn publish_probed(ops: &mut Assembler, r: LabRegisters, placement: ConcatPlacement) {
    super::emit_publish_placed(ops, r, placement.old());
    // A tracked birth counts toward the site's survival ratio.
    match placement {
        ConcatPlacement::Site(site) if site.mode == JitSiteMode::Track => {
            emit_load_u64(ops, 16, site.record);
            dynasm!(ops ; .arch aarch64 ; ldr w17, [x16, JIT_SITE_CREATED_OFFSET]
                ; add w17, w17, #1 ; str w17, [x16, JIT_SITE_CREATED_OFFSET]);
        }
        ConcatPlacement::Site(_) => {}
        ConcatPlacement::Record(record) => {
            dynasm!(ops ; .arch aarch64 ; cbz X(record), >counted
                ; ldrb w17, [X(record), JIT_SITE_DECISION_OFFSET]
                ; tbnz w17, JIT_SITE_DECIDED_BIT.trailing_zeros(), >counted
                ; ldrh w17, [X(record), JIT_SITE_ID_OFFSET]
                ; strh w17, [X(r.candidate), JIT_HEADER_SITE_BYTES]
                ; ldr w17, [X(record), JIT_SITE_CREATED_OFFSET]
                ; add w17, w17, #1 ; str w17, [X(record), JIT_SITE_CREATED_OFFSET]
                ; counted:);
        }
    }
}
/// The cell-size rounding mask.
const fn otter_gc_cell_mask() -> u32 {
    (otter_vm::jit::JIT_CELL_SIZE - 1) as u32
}

/// A sequential result of the summed length in `W(r.scratch)`: Latin-1 when
/// both sides are, else WTF-16.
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
    let align = otter_gc_cell_mask();
    let reserve = latin && inputs.reserve_private_tail && !placement.old();
    let slack = if reserve { 8 } else { 0 };
    if latin {
        dynasm!(ops ; .arch aarch64 ; add WSP(r.size), WSP(r.scratch), p.string_body_size + align + slack);
    } else {
        dynasm!(ops ; .arch aarch64 ; lsl W(r.size), W(r.scratch), #1
            ; add WSP(r.size), WSP(r.size), p.string_body_size + align);
    }
    dynasm!(ops ; .arch aarch64 ; and WSP(r.size), W(r.size), !align);
    let tag = if latin {
        p.seq_latin1_tag
    } else {
        p.seq_flat_tag
    };
    dynasm!(ops ; .arch aarch64 ; mov w16,W(r.scratch));
    initialize_flat(ops, context, p, r, placement, tag, slow);
    if reserve {
        dynasm!(ops ; .arch aarch64
            ; ldr w16, [X(r.candidate), p.string_len_byte]
            ; add x16, XSP(r.candidate), w16, uxtw
            ; stur xzr, [x16, p.string_body_size as i32]
            ; mov w16, #1 ; strb w16, [X(r.candidate), p.private_tail_byte]);
    }
    dynasm!(ops ; .arch aarch64 ; add XSP(r.scratch),XSP(r.candidate),p.string_body_size);
    for (input, count) in inputs.values.into_iter().zip(inputs.latin1_lengths) {
        emit_value(ops, 16, input);
        if count != 0 {
            if latin {
                emit_copy_packet(ops, p, r.scratch, count);
            } else {
                for offset in 0..u32::from(count) {
                    dynasm!(ops ; .arch aarch64 ; ldrb w17,[x16,p.string_body_size + offset]
                        ; strh w17,[X(r.scratch)],#2);
                }
            }
            continue;
        }
        if latin {
            dynasm!(ops ; .arch aarch64 ; ldr w17,[x16,p.string_len_byte]
                ; add x16,x16,p.string_body_size);
            emit_copy_bytes(ops, r.scratch);
        } else {
            let wide = ops.new_dynamic_label();
            let next = ops.new_dynamic_label();
            dynasm!(ops ; .arch aarch64
                ; ldrb w17,[x16,p.string_repr_byte]
                ; cmp w17,u32::from(p.seq_flat_tag)
                ; ldr w17,[x16,p.string_len_byte] ; add x16,x16,p.string_body_size
                ; b.eq =>wide);
            emit_widen_latin1(ops, r.scratch);
            dynasm!(ops ; .arch aarch64 ; b =>next ; =>wide
                ; lsl w17,w17,#1);
            emit_copy_bytes(ops, r.scratch);
            dynasm!(ops ; .arch aarch64 ; =>next);
        }
    }
    publish_probed(ops, r, placement);
}

fn emit_copy_packet(ops: &mut Assembler, p: JitStringLayout, dest: u8, count: u8) {
    match count {
        1 => dynasm!(ops ; .arch aarch64 ; ldrb w17,[x16,p.string_body_size]
            ; strb w17,[X(dest)],#1),
        2 => dynasm!(ops ; .arch aarch64 ; ldrh w17,[x16,p.string_body_size]
            ; strh w17,[X(dest)],#2),
        3 => dynasm!(ops ; .arch aarch64 ; ldrh w17,[x16,p.string_body_size]
            ; strh w17,[X(dest)],#2 ; ldrb w17,[x16,p.string_body_size + 2]
            ; strb w17,[X(dest)],#1),
        4 => dynasm!(ops ; .arch aarch64 ; ldr w17,[x16,p.string_body_size]
            ; str w17,[X(dest)],#4),
        _ => unreachable!("Latin-1 packet width"),
    }
}

/// Copy up to 24 bytes from x16 to the fresh payload and advance its cursor.
/// The first and last windows can overlap and agree byte for byte.
fn emit_copy_bytes(ops: &mut Assembler, dest: u8) {
    dynasm!(ops ; .arch aarch64
        ; cmp w17,#8 ; b.hs >block
        ; cmp w17,#4 ; b.hs >words
        ; cmp w17,#2 ; b.hs >halves
        ; cbz w17,>done
        ; ldrb w16,[x16] ; strb w16,[X(dest)],#1 ; b >done
        ; halves:
        ; ldr h31,[x16] ; str h31,[X(dest)]
        ; sub w17,w17,#2
        ; ldr h31,[x16,w17,uxtw] ; str h31,[X(dest),w17,uxtw]
        ; add X(dest),X(dest),x17 ; add XSP(dest),XSP(dest),#2 ; b >done
        ; words:
        ; ldr s31,[x16] ; str s31,[X(dest)]
        ; sub w17,w17,#4
        ; ldr s31,[x16,w17,uxtw] ; str s31,[X(dest),w17,uxtw]
        ; add X(dest),X(dest),x17 ; add XSP(dest),XSP(dest),#4 ; b >done
        ; block:
        ; cmp w17,#16 ; b.hs >quad
        ; ldr d31,[x16] ; str d31,[X(dest)] ; b >last
        ; quad:
        ; ldr q31,[x16] ; str q31,[X(dest)]
        ; last:
        ; sub w17,w17,#8
        ; ldr d31,[x16,w17,uxtw] ; str d31,[X(dest),w17,uxtw]
        ; add X(dest),X(dest),x17 ; add XSP(dest),XSP(dest),#8
        ; done:);
}

/// Widen up to twelve Latin-1 units into the fresh WTF-16 payload.
fn emit_widen_latin1(ops: &mut Assembler, dest: u8) {
    dynasm!(ops ; .arch aarch64
        ; cmp w17,#8 ; b.lo >tail
        ; ldr d31,[x16],#8 ; ushll v31.h8,v31.b8,#0
        ; str q31,[X(dest)],#16 ; sub w17,w17,#8
        ; tail:
        ; cbz w17,>done
        ; widen:
        ; ldr b31,[x16],#1
        ; str h31,[X(dest)],#2
        ; subs w17,w17,#1 ; b.ne <widen
        ; done:);
}
