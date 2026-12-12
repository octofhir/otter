//! Canonical-home initialization of ordinary literal cells on the shared LAB.
//!
//! # Contents
//! - Static shaped objects and tagged/numeric dense arrays.
//! - Literal shells over shared data or short private numeric copies.
//! - Read-only input recipes and complete two-cell initialization.
//!
//! # Invariants
//! Inputs are initialized tagged homes or immediate constants. Realm/limit
//! misses precede effects. All shell/slab fields, element words and hole bits
//! are initialized before the single cursor publication. Fits cannot collect;
//! fresh young cells need no initializing write barrier. An old cell's
//! initialization is fenced before publication during an active marking phase.
//! Only the four declared GP temporaries, x16/x17 and reserved d31 are clobbered.
//! Each field's selected record comes from the Graph plan; an observing record
//! updates its defining summary through a noncollecting leaf on an inline
//! membership miss, before the cell becomes visible. An all-zero literal emits
//! no observation and keeps the LAB buffer register live to publication.
//!
//! # See also
//! `otter_vm::jit::JitLiteralAllocationPlans` owns geometry and source semantics.

use super::empty::emit_source_realm_guard;
use super::{emit_fixed_bump, emit_merge_birth_mask};
use crate::allocation::{AllocationValue, LabRegisters, LiteralNumbers};
use crate::artifact::relocation::{RelocationCapture, RelocationTarget};
use crate::entry::{
    ALLOC_WINDOW_LAB_OFFSET, ALLOC_WINDOW_OLD_LAB_OFFSET, VALUE_HOLE, VALUE_UNDEFINED,
};
use crate::field_store::FieldStoreOwner;
use crate::template::arm64::values::{emit_load_symbol_u64, emit_load_u64};
use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, aarch64::Assembler, dynasm};
use otter_vm::jit::{
    JitAllocationSite, JitArrayLiteralAllocationPlan, JitArrayStorage,
    JitBoilerplateArrayAllocationPlan, JitDenseArrayAllocationPlan, JitObjectLiteralAllocationPlan,
    JitSiteMode,
};

/// The window offset of the buffer a site's cells are carved from.
fn lab_offset(site: JitAllocationSite) -> u32 {
    if site.mode == JitSiteMode::Old {
        ALLOC_WINDOW_OLD_LAB_OFFSET
    } else {
        ALLOC_WINDOW_LAB_OFFSET
    }
}
use otter_vm::value::tag;

fn emit_load_input(ops: &mut Assembler, input: AllocationValue) {
    match input {
        AllocationValue::Register(register) => {
            dynasm!(ops ; .arch aarch64 ; mov X(16), X(register));
        }
        AllocationValue::Constant(value) => emit_load_u64(ops, 16, value),
        AllocationValue::StackByte(byte) if byte <= 32760 && byte.is_multiple_of(8) => {
            dynasm!(ops ; .arch aarch64 ; ldr x16, [sp, byte]);
        }
        AllocationValue::StackByte(byte) => {
            emit_load_u64(ops, 17, u64::from(byte));
            dynasm!(ops ; .arch aarch64 ; add x17, sp, x17 ; ldr x16, [x17]);
        }
        AllocationValue::StackInt32(_) => unreachable!("literal inputs are already boxed"),
    }
}

pub(crate) fn emit_object_literal(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    routines: &crate::routines::RoutineRequest<'_>,
    view: &otter_vm::JitCompileSnapshot,
    context: u8,
    realm: u32,
    plan: &JitObjectLiteralAllocationPlan,
    site: JitAllocationSite,
    fields: &[FieldStoreOwner],
    inputs: &[AllocationValue],
    regs: LabRegisters,
    slow: DynamicLabel,
) {
    assert_eq!(inputs.len(), plan.value_count as usize);
    assert_eq!(inputs.len(), fields.len());
    emit_source_realm_guard(ops, context, realm, regs.scratch, slow);
    let old = site.mode == JitSiteMode::Old;
    emit_fixed_bump(ops, context, lab_offset(site), regs, plan.cell_bytes, slow);
    let candidate = regs.candidate;
    assert_eq!(plan.shape_byte, 8);
    let start = plan
        .fields
        .inline_byte(otter_vm::object::FieldLocation::inline(0));
    emit_load_u64(ops, 16, site.header_word(plan.header_word));
    emit_merge_birth_mask(ops, regs.buffer, old);
    emit_load_u64(ops, 17, u64::from(plan.shape));
    dynasm!(ops ; .arch aarch64 ; stp x16, x17, [X(candidate)]);
    for byte in (16..start).step_by(8) {
        dynasm!(ops ; .arch aarch64 ; str xzr, [X(candidate), byte]);
    }
    let value = |index: u32| {
        inputs
            .get(index as usize)
            .copied()
            .unwrap_or(AllocationValue::Constant(VALUE_UNDEFINED))
    };
    let observed = |index: u32| {
        fields
            .get(index as usize)
            .filter(|record| record.observes())
    };
    let mut reused_buffer = false;
    let mut index = 0;
    while index < plan.inline_capacity {
        let byte = plan
            .fields
            .inline_byte(otter_vm::object::FieldLocation::inline(index));
        if let Some(record) = observed(index) {
            super::emit_value(ops, regs.buffer, value(index));
            crate::arm64::field_type::emit_observe_known(
                ops,
                relocations,
                routines,
                view,
                regs.scratch,
                regs.buffer,
                record,
            );
            dynasm!(ops ; .arch aarch64 ; str X(regs.buffer), [X(candidate), byte]);
            reused_buffer = true;
        } else if index + 1 < plan.inline_capacity && byte <= 504 && observed(index + 1).is_none() {
            super::emit_value(ops, 16, value(index));
            super::emit_value(ops, 17, value(index + 1));
            dynasm!(ops ; .arch aarch64 ; stp x16, x17, [X(candidate), byte as i32]);
            index += 1;
        } else {
            super::emit_value(ops, 16, value(index));
            dynasm!(ops ; .arch aarch64 ; str x16, [X(candidate), byte]);
        }
        index += 1;
    }
    if reused_buffer {
        dynasm!(ops ; .arch aarch64 ; ldr X(regs.buffer), [X(context), lab_offset(site)]);
    }
    super::emit_publish_placed(ops, regs, old);
}

pub(crate) fn emit_array_literal(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    context: u8,
    realm: u32,
    cage_base: u64,
    plan: JitArrayLiteralAllocationPlan,
    site: JitAllocationSite,
    inputs: &[AllocationValue],
    regs: LabRegisters,
    slow: DynamicLabel,
) {
    assert_eq!(inputs.len(), plan.value_count as usize);
    if realm != 0 {
        dynasm!(ops ; .arch aarch64 ; b =>slow);
        return;
    }
    emit_source_realm_guard(ops, context, realm, regs.scratch, slow);
    let numbers = LiteralNumbers::classify(inputs);
    if numbers == LiteralNumbers::Tagged {
        if site.mode == JitSiteMode::Old {
            dynasm!(ops ; .arch aarch64 ; b =>slow);
        } else {
            emit_dense_array(
                ops,
                relocations,
                context,
                cage_base,
                plan.tagged,
                site,
                inputs,
                regs,
                slow,
                false,
            );
        }
        return;
    }
    let may_be_int = numbers == LiteralNumbers::Any;
    // A tenured array is carved only numeric: tagged elements would need
    // their old slab remembered, which the committed allocation owns.
    let tagged = if site.mode == JitSiteMode::Old {
        slow
    } else {
        ops.new_dynamic_label()
    };
    let done = ops.new_dynamic_label();
    // Match the canonical allocator's number-or-hole classification before
    // either reservation; classification itself cannot alter the heap.
    // Intersect number tags, skipping holes. Only an all-Int32 prefix
    // retains the whole tag. Preserve this word across the GP-only bump.
    if may_be_int {
        emit_load_u64(ops, regs.scratch, tag::NUMBER_TAG);
    }
    for input in inputs {
        if matches!(input, AllocationValue::Constant(_)) {
            continue;
        }
        let next = ops.new_dynamic_label();
        emit_load_input(ops, *input);
        dynasm!(ops ; .arch aarch64
            ; cmp x16, VALUE_HOLE as u32 ; b.eq =>next
            ; tst x16, tag::NUMBER_TAG ; b.eq =>tagged);
        if may_be_int {
            dynasm!(ops ; .arch aarch64 ; and X(regs.scratch), X(regs.scratch), x16);
        }
        dynasm!(ops ; .arch aarch64 ; =>next);
    }
    if may_be_int {
        dynasm!(ops ; .arch aarch64 ; fmov d31, X(regs.scratch));
    }
    emit_dense_array(
        ops,
        relocations,
        context,
        cage_base,
        plan.numeric,
        site,
        inputs,
        regs,
        slow,
        may_be_int,
    );
    if site.mode != JitSiteMode::Old {
        dynasm!(ops ; .arch aarch64 ; b =>done ; =>tagged);
        emit_dense_array(
            ops,
            relocations,
            context,
            cage_base,
            plan.tagged,
            site,
            inputs,
            regs,
            slow,
            false,
        );
    }
    dynasm!(ops ; .arch aarch64 ; =>done);
}

/// Reserve a shell with shared old storage or a short, packed numeric copy.
/// The copy and its empty bitmap are complete at the one LAB publication.
pub(crate) fn emit_boilerplate_array(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    context: u8,
    realm: u32,
    cage_base: u64,
    plan: JitBoilerplateArrayAllocationPlan,
    site: JitAllocationSite,
    regs: LabRegisters,
    slow: DynamicLabel,
) {
    if realm != 0 {
        dynasm!(ops ; .arch aarch64 ; b =>slow);
        return;
    }
    emit_source_realm_guard(ops, context, realm, regs.scratch, slow);
    let old = site.mode == JitSiteMode::Old;
    let private = plan
        .private_slab()
        .filter(|_| site.mode != JitSiteMode::Old);
    emit_fixed_bump(
        ops,
        context,
        lab_offset(site),
        regs,
        plan.shell.cell_bytes + private.map_or(0, |geometry| geometry.slab_bytes),
        slow,
    );
    let shell = regs.candidate;
    emit_load_u64(ops, 16, site.header_word(plan.shell.header_word));
    emit_merge_birth_mask(ops, regs.buffer, old);
    emit_load_u64(ops, 17, plan.map_and_length);
    dynasm!(ops ; .arch aarch64 ; stp x16, x17, [X(shell)]);
    emit_load_symbol_u64(
        ops,
        relocations,
        16,
        cage_base,
        RelocationTarget::GcCageBase,
    );
    if let Some(geometry) = private {
        let slab = regs.scratch;
        let count = plan.slab_and_length >> 32;
        let kind = plan.layout_word & 0xff_0000_0000;
        let bytes = geometry.bitmap_byte - geometry.data_byte;
        debug_assert_eq!(geometry.bitmap_words, 1);
        // x16 holds the cage. Initialize both the compressed edge and
        // the full data cache before using x16 as the source pointer.
        dynasm!(ops ; .arch aarch64
            ; add XSP(slab), XSP(shell), plan.shell.cell_bytes
            ; sub x17, X(slab), x16
            ; str w17, [X(shell), geometry.shell_slab_byte]
            ; add x17, XSP(slab), geometry.data_byte
            ; stp x17, xzr, [X(shell), 16]);
        emit_load_u64(ops, 17, count);
        dynasm!(ops ; .arch aarch64 ; str w17, [X(shell), geometry.shell_len_byte]);
        emit_load_u64(ops, 17, kind | count);
        dynasm!(ops ; .arch aarch64 ; str x17, [X(shell), 40]);
        emit_load_u64(ops, 17, geometry.slab_header_word);
        dynasm!(ops ; .arch aarch64 ; str x17, [X(slab)]);
        emit_load_u64(ops, 17, count | (count << 32));
        dynasm!(ops ; .arch aarch64 ; str x17, [X(slab), geometry.capacity_byte]);
        emit_load_u64(ops, 17, kind);
        dynasm!(ops ; .arch aarch64 ; str x17, [X(slab), geometry.hole_count_byte]);
        emit_load_u64(ops, 17, u64::from(u32::MAX));
        dynasm!(ops ; .arch aarch64 ; str x17, [X(slab), geometry.dirty_start_byte]);
        for offset in (geometry.bitmap_byte..geometry.slab_bytes).step_by(8) {
            dynasm!(ops ; .arch aarch64 ; str xzr, [X(slab), offset]);
        }
        emit_load_u64(ops, 17, u64::from(plan.data_offset));
        dynasm!(ops ; .arch aarch64 ; add x16, x16, x17);
        let data = plan.shell.cell_bytes + geometry.data_byte;
        for offset in (0..bytes & !15).step_by(16) {
            dynasm!(ops ; .arch aarch64
                ; ldp x17, X(slab), [x16, offset as i32]
                ; stp x17, X(slab), [X(shell), (data + offset) as i32]);
        }
        if bytes & 8 != 0 {
            dynasm!(ops ; .arch aarch64
                ; ldr x17, [x16, bytes - 8]
                ; str x17, [X(shell), data + bytes - 8]);
        }
    } else {
        emit_load_u64(ops, 17, u64::from(plan.data_offset));
        dynasm!(ops ; .arch aarch64 ; add x16, x16, x17);
        dynasm!(ops ; .arch aarch64 ; stp x16, xzr, [X(shell), 16]);
        emit_load_u64(ops, 16, plan.slab_and_length);
        emit_load_u64(ops, 17, plan.layout_word);
        dynasm!(ops ; .arch aarch64 ; stp x16, x17, [X(shell), 32]);
    }
    super::emit_publish_placed(ops, regs, old);
}

fn emit_dense_array(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    context: u8,
    cage_base: u64,
    plan: JitDenseArrayAllocationPlan,
    site: JitAllocationSite,
    inputs: &[AllocationValue],
    regs: LabRegisters,
    slow: DynamicLabel,
    may_be_int: bool,
) {
    let shell = regs.candidate;
    let slab = regs.scratch;
    let count = inputs.len() as u32;
    // The shell carries the site; the slab is born where the shell is.
    let slab_site = JitAllocationSite {
        mode: if site.mode == JitSiteMode::Old {
            JitSiteMode::Old
        } else {
            JitSiteMode::Young
        },
        ..site
    };
    let old = site.mode == JitSiteMode::Old;
    emit_fixed_bump(
        ops,
        context,
        lab_offset(site),
        regs,
        plan.shell.cell_bytes + plan.slab_bytes,
        slow,
    );
    dynasm!(ops ; .arch aarch64 ; add XSP(slab), XSP(shell), plan.shell.cell_bytes);
    emit_load_u64(ops, 16, site.header_word(plan.shell.header_word));
    emit_merge_birth_mask(ops, regs.buffer, old);
    dynasm!(ops ; .arch aarch64 ; str x16, [X(shell)]);
    emit_load_u64(ops, 16, plan.shell.map_word);
    dynasm!(ops ; .arch aarch64 ; str x16, [X(shell), 8]);
    for byte in (16..plan.shell.cell_bytes).step_by(8) {
        dynasm!(ops ; .arch aarch64 ; str xzr, [X(shell), byte]);
    }
    emit_load_u64(ops, 16, slab_site.header_word(plan.slab_header_word));
    emit_merge_birth_mask(ops, regs.buffer, old);
    dynasm!(ops ; .arch aarch64 ; str x16, [X(slab)]);
    // Every data slot is initialized below, including the zero payload
    // of a hole. Only metadata, the bitmap and alignment padding need clearing.
    for byte in (8..plan.data_byte)
        .chain(plan.bitmap_byte..plan.slab_bytes)
        .step_by(8)
    {
        dynasm!(ops ; .arch aarch64 ; str xzr, [X(slab), byte]);
    }
    emit_load_u64(ops, 16, u64::from(count));
    dynasm!(ops
        ; .arch aarch64
        ; str w16, [X(slab), plan.capacity_byte]
        ; str w16, [X(slab), plan.len_byte]
        ; str w16, [X(shell), plan.shell_length_byte]
        ; str w16, [X(shell), plan.shell_len_byte]
        ; str w16, [X(shell), plan.shell_capacity_byte]
    );
    emit_load_u64(ops, 16, u64::from(plan.initial_kind));
    dynasm!(ops ; .arch aarch64 ; strb w16, [X(slab), plan.kind_byte]);
    emit_load_u64(ops, 16, u64::from(u32::MAX));
    dynasm!(ops ; .arch aarch64 ; str w16, [X(slab), plan.dirty_start_byte]);
    if may_be_int {
        dynasm!(ops ; .arch aarch64 ; fmov X(regs.buffer), d31);
    }
    for (index, input) in inputs.iter().enumerate() {
        let byte = plan.data_byte + index as u32 * 8;
        emit_load_input(ops, *input);
        if plan.bitmap_words == 0 {
            dynasm!(ops ; .arch aarch64 ; str x16, [X(slab), byte]);
            continue;
        }
        let hole = ops.new_dynamic_label();
        let double = ops.new_dynamic_label();
        let mixed = ops.new_dynamic_label();
        let initialized = ops.new_dynamic_label();
        dynasm!(ops ; .arch aarch64 ; cmp x16, VALUE_HOLE as u32 ; b.eq =>hole);
        emit_load_u64(ops, 17, tag::NUMBER_TAG);
        if may_be_int {
            dynasm!(ops
            ; .arch aarch64
            ; cmp X(regs.buffer), x17
            ; b.ne =>mixed
            ; mov w16, w16
            ; str x16, [X(slab), byte]
            ; b =>initialized
            ; =>mixed);
        }
        dynasm!(ops ; .arch aarch64
            ; cmp x16, x17
            ; b.lo =>double
            ; scvtf d31, w16
            ; str d31, [X(slab), byte]
            ; b =>initialized
            ; =>double
        );
        emit_load_u64(ops, 17, tag::DOUBLE_ENCODE_OFFSET);
        dynasm!(ops ; .arch aarch64 ; sub x16, x16, x17 ; str x16, [X(slab), byte] ; b =>initialized ; =>hole);
        let bitmap_byte = plan.bitmap_byte + index as u32 / 64 * 8;
        emit_load_u64(ops, 17, 1u64 << (index % 64));
        dynasm!(ops
            ; .arch aarch64
            ; ldr x16, [X(slab), bitmap_byte]
            ; orr x16, x16, x17
            ; str x16, [X(slab), bitmap_byte]
            ; ldr w16, [X(slab), plan.hole_count_byte]
            ; add w16, w16, #1
            ; str w16, [X(slab), plan.hole_count_byte]
            ; str xzr, [X(slab), byte]
            ; =>initialized
        );
    }
    if plan.bitmap_words != 0 && !may_be_int {
        let holey = u32::from(JitArrayStorage::current().numeric.holey_kind);
        dynasm!(ops ; .arch aarch64
            ; ldr w17, [X(slab), plan.hole_count_byte]
            ; cbz w17, >complete
            ; mov w16, holey
            ; strb w16, [X(slab), plan.kind_byte]
            ; complete:);
    } else if may_be_int {
        let storage = JitArrayStorage::current();
        emit_load_u64(ops, 17, tag::NUMBER_TAG);
        dynasm!(ops ; .arch aarch64
            ; cmp X(regs.buffer), x17
            ; mov w16, u32::from(storage.packed_int32_kind)
            ; mov w17, u32::from(storage.numeric.packed_kind)
            ; csel w16, w16, w17, eq
            ; ldr w17, [X(slab), plan.hole_count_byte]
            ; cbz w17, >selected
            ; mov w16, u32::from(storage.holey_int32_kind)
            ; mov w17, u32::from(storage.numeric.holey_kind)
            ; csel w16, w16, w17, eq
            ; selected:
            ; strb w16, [X(slab), plan.kind_byte]);
    }
    // Raw handles are compressed offsets; the cache remains a full data
    // address. Both are owned by ArrayBody's traced relocation refresh.
    emit_load_symbol_u64(
        ops,
        relocations,
        16,
        cage_base,
        RelocationTarget::GcCageBase,
    );
    dynasm!(ops
        ; .arch aarch64
        ; sub x16, X(slab), x16
        ; str w16, [X(shell), plan.shell_slab_byte]
        ; add x16, XSP(slab), plan.data_byte
        ; str x16, [X(shell), plan.shell_data_byte]
        ; ldrb w16, [X(slab), plan.kind_byte]
        ; strb w16, [X(shell), plan.shell_kind_byte]
        ; ldr X(regs.buffer), [X(context), lab_offset(site)]
    );
    super::emit_publish_placed(ops, regs, old);
}

#[cfg(test)]
#[path = "literal_tests.rs"]
mod tests;
