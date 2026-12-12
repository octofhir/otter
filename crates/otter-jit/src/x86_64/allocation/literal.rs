//! Canonical-home literal initialization on the shared x86 LAB.
//!
//! # Contents
//! - Static shaped objects and tagged/numeric dense two-cell arrays.
//! - Literal shells over shared data or short private numeric copies.
//! - Immutable input recipes and full shell/slab initialization.
//!
//! # Invariants
//! - Inputs are initialized tagged homes or immediate constants.
//! - Realm/limit misses precede effects. Fits cannot collect or reenter.
//! - Each field's selected record comes from the Graph plan. Observing
//!   records update defining summaries before publication; an inline
//!   membership miss uses a noncollecting metadata leaf. An all-zero literal
//!   emits no observation and keeps the LAB buffer register live.
//! - Every field, data word and hole bit precedes the single LAB publication.
//! - Only four declared GP temporaries, r10/r11, flags and XMM15 are clobbered.
//! - Fresh young cells need no initializing write barrier; the result is late.
//!
//! # See also
//! - `otter_vm::jit::JitLiteralAllocationPlans` owns geometry/source semantics.
//! - [`super`] owns the target LAB probe and allocation accounting.

use super::empty::emit_source_realm_guard;
use super::{emit_fixed_bump, emit_merge_birth_mask, emit_publish};
use crate::allocation::{AllocationValue, LabRegisters, LiteralNumbers};
use crate::artifact::relocation::{RelocationCapture, RelocationTarget};
use crate::entry::{
    ALLOC_WINDOW_LAB_OFFSET, ALLOC_WINDOW_OLD_LAB_OFFSET, LAB_TOP_OFFSET, VALUE_HOLE,
    VALUE_UNDEFINED,
};
use crate::field_store::FieldStoreOwner;
use crate::x86_64::values::{emit_load_symbol_u64, emit_load_u64};
use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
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
            dynasm!(ops ; .arch x64 ; mov Rq(10), Rq(register));
        }
        AllocationValue::Constant(value) => emit_load_u64(ops, 10, value),
        AllocationValue::StackByte(byte) => {
            let byte = i32::try_from(byte).expect("validated canonical tagged-home offset");
            dynasm!(ops ; .arch x64 ; mov r10, [rsp + byte]);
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
    emit_fixed_bump(ops, context, lab_offset(site), regs, plan.cell_bytes, slow);
    let candidate = regs.candidate;
    emit_load_u64(ops, 10, site.header_word(plan.header_word));
    emit_merge_birth_mask(ops, regs.buffer, site.mode == JitSiteMode::Old);
    dynasm!(ops ; .arch x64 ; mov [Rq(candidate)], r10);
    assert_eq!(plan.shape_byte, 8);
    if let Ok(shape) = i32::try_from(plan.shape) {
        dynasm!(ops ; .arch x64 ; mov QWORD [Rq(candidate) + 8], shape);
    } else {
        emit_load_u64(ops, 10, u64::from(plan.shape));
        dynasm!(ops ; .arch x64 ; mov [Rq(candidate) + 8], r10);
    }
    let start = plan
        .fields
        .inline_byte(otter_vm::object::FieldLocation::inline(0));
    for byte in (16..start).step_by(8) {
        dynasm!(ops ; .arch x64 ; mov QWORD [Rq(candidate) + byte as i32], 0);
    }
    let mut reused_buffer = false;
    for index in 0..plan.inline_capacity {
        let byte = plan
            .fields
            .inline_byte(otter_vm::object::FieldLocation::inline(index)) as i32;
        let input = inputs
            .get(index as usize)
            .copied()
            .unwrap_or(AllocationValue::Constant(VALUE_UNDEFINED));
        if let Some(record) = fields
            .get(index as usize)
            .filter(|record| record.observes())
        {
            super::emit_value(ops, regs.buffer, input);
            crate::x86_64::field_type::emit_observe_known(
                ops,
                relocations,
                routines,
                view,
                regs.scratch,
                regs.buffer,
                record,
            );
            dynasm!(ops ; .arch x64 ; mov [Rq(candidate) + byte], Rq(regs.buffer));
            reused_buffer = true;
        } else {
            super::emit_value(ops, 10, input);
            dynasm!(ops ; .arch x64 ; mov [Rq(candidate) + byte], r10);
        }
    }
    if reused_buffer {
        dynasm!(ops ; .arch x64 ; mov Rq(regs.buffer), [Rq(context) + lab_offset(site) as i32]);
    }
    emit_publish(ops, regs);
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
    debug_assert_eq!(regs.size, 11);
    debug_assert!(
        [regs.buffer, regs.candidate, regs.end, regs.scratch]
            .iter()
            .all(|register| ![10, 11].contains(register))
    );
    if realm != 0 {
        dynasm!(ops ; .arch x64 ; jmp =>slow);
        return;
    }
    emit_source_realm_guard(ops, context, realm, regs.scratch, slow);
    let numbers = LiteralNumbers::classify(inputs);
    if numbers == LiteralNumbers::Tagged {
        if site.mode == JitSiteMode::Old {
            dynasm!(ops ; .arch x64 ; jmp =>slow);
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
    // The canonical allocator chooses numeric storage for numbers or holes.
    // Classify before reservation; a miss leaves the complete LAB untouched.
    // Intersect number tags, skipping holes. Only an all-Int32 prefix
    // retains the whole tag. Preserve this word across the GP-only bump.
    if may_be_int {
        emit_load_u64(ops, regs.scratch, tag::NUMBER_TAG);
    }
    emit_load_u64(ops, regs.buffer, tag::NUMBER_TAG);
    for input in inputs {
        if matches!(input, AllocationValue::Constant(_)) {
            continue;
        }
        let next = ops.new_dynamic_label();
        emit_load_input(ops, *input);
        dynasm!(ops ; .arch x64
            ; cmp r10, VALUE_HOLE as i32 ; je =>next
            ; test r10, Rq(regs.buffer) ; jz =>tagged);
        if may_be_int {
            dynasm!(ops ; .arch x64 ; and Rq(regs.scratch), r10);
        }
        dynasm!(ops ; .arch x64 ; =>next);
    }
    if may_be_int {
        dynasm!(ops ; .arch x64 ; movq xmm15, Rq(regs.scratch));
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
        dynasm!(ops ; .arch x64 ; jmp =>done ; =>tagged);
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
    dynasm!(ops ; .arch x64 ; =>done);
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
        dynasm!(ops ; .arch x64 ; jmp =>slow);
        return;
    }
    emit_source_realm_guard(ops, context, realm, regs.scratch, slow);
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
    emit_load_u64(ops, 10, site.header_word(plan.shell.header_word));
    emit_merge_birth_mask(ops, regs.buffer, site.mode == JitSiteMode::Old);
    dynasm!(ops ; .arch x64 ; mov [Rq(shell)], r10);
    emit_load_u64(ops, 10, plan.map_and_length);
    dynasm!(ops ; .arch x64 ; mov [Rq(shell) + 8], r10);
    emit_load_symbol_u64(
        ops,
        relocations,
        10,
        cage_base,
        RelocationTarget::GcCageBase,
    );
    if let Some(geometry) = private {
        let slab = regs.scratch;
        let count = plan.slab_and_length >> 32;
        let kind = plan.layout_word & 0xff_0000_0000;
        let bytes = geometry.bitmap_byte - geometry.data_byte;
        debug_assert_eq!(geometry.bitmap_words, 1);
        dynasm!(ops ; .arch x64
            ; lea Rq(slab), [Rq(shell) + plan.shell.cell_bytes as i32]
            ; mov r11, Rq(slab)
            ; sub r11, r10
            ; mov [Rq(shell) + geometry.shell_slab_byte as i32], r11d
            ; lea r11, [Rq(slab) + geometry.data_byte as i32]
            ; mov [Rq(shell) + geometry.shell_data_byte as i32], r11
            ; mov QWORD [Rq(shell) + 24], 0
            ; mov DWORD [Rq(shell) + geometry.shell_len_byte as i32], count as i32);
        emit_load_u64(ops, 11, kind | count);
        dynasm!(ops ; .arch x64 ; mov [Rq(shell) + 40], r11);
        emit_load_u64(ops, 11, geometry.slab_header_word);
        dynasm!(ops ; .arch x64 ; mov [Rq(slab)], r11);
        emit_load_u64(ops, 11, count | (count << 32));
        dynasm!(ops ; .arch x64 ; mov [Rq(slab) + geometry.capacity_byte as i32], r11);
        emit_load_u64(ops, 11, kind);
        dynasm!(ops ; .arch x64
            ; mov [Rq(slab) + geometry.hole_count_byte as i32], r11
            ; mov r11d, -1
            ; mov [Rq(slab) + geometry.dirty_start_byte as i32], r11);
        for offset in (geometry.bitmap_byte..geometry.slab_bytes).step_by(8) {
            dynasm!(ops ; .arch x64 ; mov QWORD [Rq(slab) + offset as i32], 0);
        }
        emit_load_u64(ops, 11, u64::from(plan.data_offset));
        dynasm!(ops ; .arch x64 ; add r10, r11);
        for offset in (0..bytes & !15).step_by(16) {
            dynasm!(ops ; .arch x64
                ; movdqu xmm15, [r10 + offset as i32]
                ; movdqu [Rq(slab) + (geometry.data_byte + offset) as i32], xmm15);
        }
        if bytes & 8 != 0 {
            dynasm!(ops ; .arch x64
                ; mov r11, [r10 + (bytes - 8) as i32]
                ; mov [Rq(slab) + (geometry.bitmap_byte - 8) as i32], r11);
        }
    } else {
        if let Ok(offset) = i32::try_from(plan.data_offset) {
            dynasm!(ops ; .arch x64 ; add r10, offset);
        } else {
            dynasm!(ops ; .arch x64 ; mov r11d, plan.data_offset as i32 ; add r10, r11);
        }
        dynasm!(ops ; .arch x64 ; mov [Rq(shell) + 16], r10 ; mov QWORD [Rq(shell) + 24], 0);
        emit_load_u64(ops, 10, plan.slab_and_length);
        dynasm!(ops ; .arch x64 ; mov [Rq(shell) + 32], r10);
        emit_load_u64(ops, 10, plan.layout_word);
        dynasm!(ops ; .arch x64 ; mov [Rq(shell) + 40], r10);
    }
    emit_publish(ops, regs);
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
    dynasm!(ops ; .arch x64 ; lea Rq(slab), [Rq(shell) + plan.shell.cell_bytes as i32]);
    emit_load_u64(ops, 10, site.header_word(plan.shell.header_word));
    emit_merge_birth_mask(ops, regs.buffer, old);
    dynasm!(ops ; .arch x64 ; mov [Rq(shell)], r10);
    dynasm!(ops ; .arch x64 ; mov QWORD [Rq(shell) + 8], plan.shell.map_word as i32);
    for byte in (16..plan.shell.cell_bytes).step_by(8) {
        dynasm!(ops ; .arch x64 ; mov QWORD [Rq(shell) + byte as i32], 0);
    }
    emit_load_u64(ops, 10, slab_site.header_word(plan.slab_header_word));
    emit_merge_birth_mask(ops, regs.buffer, old);
    dynasm!(ops ; .arch x64 ; mov [Rq(slab)], r10);
    // Every data slot is initialized below, including the zero payload
    // of a hole. Only metadata, the bitmap and alignment padding need clearing.
    for byte in (8..plan.data_byte)
        .chain(plan.bitmap_byte..plan.slab_bytes)
        .step_by(8)
    {
        dynasm!(ops ; .arch x64 ; mov QWORD [Rq(slab) + byte as i32], 0);
    }
    emit_load_u64(ops, 10, u64::from(count));
    dynasm!(ops ; .arch x64
        ; mov [Rq(slab) + plan.capacity_byte as i32], r10d
        ; mov [Rq(slab) + plan.len_byte as i32], r10d
        ; mov [Rq(shell) + plan.shell_length_byte as i32], r10d
        ; mov [Rq(shell) + plan.shell_len_byte as i32], r10d
        ; mov [Rq(shell) + plan.shell_capacity_byte as i32], r10d
        ; mov BYTE [Rq(slab) + plan.kind_byte as i32], plan.initial_kind as i8
        ; mov DWORD [Rq(slab) + plan.dirty_start_byte as i32], -1
    );
    if may_be_int {
        dynasm!(ops ; .arch x64 ; movq Rq(regs.buffer), xmm15);
    }
    for (index, input) in inputs.iter().enumerate() {
        let byte = (plan.data_byte + index as u32 * 8) as i32;
        emit_load_input(ops, *input);
        if plan.bitmap_words == 0 {
            dynasm!(ops ; .arch x64 ; mov [Rq(slab) + byte], r10);
            continue;
        }
        let hole = ops.new_dynamic_label();
        let double = ops.new_dynamic_label();
        let mixed = ops.new_dynamic_label();
        let initialized = ops.new_dynamic_label();
        dynasm!(ops ; .arch x64 ; cmp r10, VALUE_HOLE as i32 ; je =>hole);
        emit_load_u64(ops, 11, tag::NUMBER_TAG);
        if may_be_int {
            dynasm!(ops ; .arch x64
            ; cmp Rq(regs.buffer), r11
            ; jne =>mixed
            ; mov r10d, r10d
            ; mov [Rq(slab) + byte], r10
            ; jmp =>initialized
            ; =>mixed);
        }
        dynasm!(ops ; .arch x64
            ; cmp r10, r11
            ; jb =>double
            ; cvtsi2sd xmm15, r10d
            ; movsd [Rq(slab) + byte], xmm15
            ; jmp =>initialized
            ; =>double
        );
        emit_load_u64(ops, 11, tag::DOUBLE_ENCODE_OFFSET);
        dynasm!(ops ; .arch x64
            ; sub r10, r11
            ; mov [Rq(slab) + byte], r10
            ; jmp =>initialized
            ; =>hole
        );
        let bitmap_byte = (plan.bitmap_byte + index as u32 / 64 * 8) as i32;
        emit_load_u64(ops, 10, 1u64 << (index % 64));
        dynasm!(ops ; .arch x64
            ; or [Rq(slab) + bitmap_byte], r10
            ; add DWORD [Rq(slab) + plan.hole_count_byte as i32], 1
            ; mov QWORD [Rq(slab) + byte], 0
            ; =>initialized
        );
    }
    if plan.bitmap_words != 0 && !may_be_int {
        let holey = JitArrayStorage::current().numeric.holey_kind as i8;
        dynasm!(ops ; .arch x64
            ; cmp DWORD [Rq(slab) + plan.hole_count_byte as i32], 0
            ; je >complete
            ; mov BYTE [Rq(slab) + plan.kind_byte as i32], holey
            ; complete:);
    } else if may_be_int {
        let storage = JitArrayStorage::current();
        emit_load_u64(ops, 11, tag::NUMBER_TAG);
        dynasm!(ops ; .arch x64
            ; cmp Rq(regs.buffer), r11
            ; mov r10d, i32::from(storage.packed_int32_kind)
            ; mov r11d, i32::from(storage.numeric.packed_kind)
            ; cmovne r10d, r11d
            ; mov r11d, i32::from(storage.holey_int32_kind)
            ; mov Rd(regs.buffer), i32::from(storage.numeric.holey_kind)
            ; cmovne r11d, Rd(regs.buffer)
            ; cmp DWORD [Rq(slab) + plan.hole_count_byte as i32], 0
            ; cmovne r10d, r11d
            ; mov [Rq(slab) + plan.kind_byte as i32], r10b);
    }
    // ArrayBody traces the compressed slab handle and refreshes its full data
    // address after movement. No raw interior pointer outlives this fit.
    emit_load_symbol_u64(
        ops,
        relocations,
        10,
        cage_base,
        RelocationTarget::GcCageBase,
    );
    dynasm!(ops ; .arch x64
        ; mov r11, Rq(slab)
        ; sub r11, r10
        ; mov [Rq(shell) + plan.shell_slab_byte as i32], r11d
        ; lea r10, [Rq(slab) + plan.data_byte as i32]
        ; mov [Rq(shell) + plan.shell_data_byte as i32], r10
        ; mov r10b, [Rq(slab) + plan.kind_byte as i32]
        ; mov [Rq(shell) + plan.shell_kind_byte as i32], r10b
        ; mov Rq(regs.buffer), [Rq(context) + lab_offset(site) as i32]
        ; mov [Rq(regs.buffer) + LAB_TOP_OFFSET as i32], Rq(regs.end)
    );
}
