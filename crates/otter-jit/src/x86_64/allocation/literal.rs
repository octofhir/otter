//! Canonical-home literal initialization on the shared x86 LAB.
//!
//! # Contents
//! - Static shaped objects and tagged/numeric dense two-cell arrays.
//! - Array shells over a literal boilerplate's shared slab.
//! - `new Array(n)`: a shell over a private slab of `n` holes, sized at run
//!   time.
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
use super::{emit_bump_probe_in, emit_publish};
use crate::allocation::{AllocationValue, LabRegisters};
use crate::artifact::relocation::{RelocationCapture, RelocationTarget};
use crate::entry::{
    ALLOC_WINDOW_LAB_OFFSET, ALLOC_WINDOW_OLD_LAB_OFFSET, LAB_TOP_OFFSET, VALUE_HOLE,
    VALUE_UNDEFINED,
};
use crate::field_store::FieldStoreOwner;
use crate::x86_64::values::{emit_load_symbol_u64, emit_load_u64};
use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
use otter_vm::jit::{
    JitAllocationSite, JitArrayLiteralAllocationPlan, JitBoilerplateArrayAllocationPlan,
    JitDenseArrayAllocationPlan, JitHoleyArrayAllocationPlan, JitObjectLiteralAllocationPlan,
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
    emit_load_u64(ops, regs.size, u64::from(plan.cell_bytes));
    emit_bump_probe_in(ops, context, lab_offset(site), regs, slow);
    let candidate = regs.candidate;
    emit_load_u64(ops, 10, site.header_word(plan.header_word));
    dynasm!(ops ; .arch x64 ; mov [Rq(candidate)], r10);
    if site.mode == JitSiteMode::Old {
        // Its fields are barriered by the graph's own nodes.
        super::emit_black_when_marking(ops, context, candidate);
    }
    let start = plan
        .fields
        .inline_byte(otter_vm::object::FieldLocation::inline(0));
    for byte in (8..start).step_by(8) {
        dynasm!(ops ; .arch x64 ; mov QWORD [Rq(candidate) + byte as i32], 0);
    }
    dynasm!(ops ; .arch x64 ; mov DWORD [Rq(candidate) + plan.shape_byte as i32], plan.shape as i32);
    for index in 0..plan.inline_capacity {
        let byte = plan
            .fields
            .inline_byte(otter_vm::object::FieldLocation::inline(index));
        match inputs.get(index as usize) {
            Some(input) => {
                emit_load_input(ops, *input);
            }
            None => emit_load_u64(ops, 10, VALUE_UNDEFINED),
        }
        dynasm!(ops ; .arch x64 ; mov [Rq(candidate) + byte as i32], r10);
    }
    let mut observed = false;
    for (index, record) in fields
        .iter()
        .enumerate()
        .filter(|(_, record)| record.observes())
    {
        let byte = plan
            .fields
            .inline_byte(otter_vm::object::FieldLocation::inline(index as u32));
        dynasm!(ops ; .arch x64 ; mov r10, [Rq(candidate) + byte as i32]);
        dynasm!(ops ; .arch x64 ; mov Rq(regs.buffer), r10);
        emit_load_u64(ops, regs.scratch, u64::from(record.owner_shape));
        crate::x86_64::field_type::emit_observe_known(
            ops,
            relocations,
            routines,
            view,
            regs.scratch,
            regs.buffer,
            record,
        );
        observed = true;
    }
    if observed {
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
    for input in inputs {
        let next = ops.new_dynamic_label();
        emit_load_input(ops, *input);
        emit_load_u64(ops, 11, VALUE_HOLE);
        dynasm!(ops ; .arch x64 ; cmp r10, r11 ; je =>next);
        emit_load_u64(ops, 11, tag::NUMBER_TAG);
        dynasm!(ops ; .arch x64 ; test r10, r11 ; jz =>tagged ; =>next);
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
        );
    }
    dynasm!(ops ; .arch x64 ; =>done);
}

/// Carve one array shell over a literal boilerplate's shared slab. The slab
/// is old and immutable, so the shell owes no barrier wherever it is born.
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
    emit_load_u64(ops, regs.size, u64::from(plan.shell.cell_bytes));
    emit_bump_probe_in(ops, context, lab_offset(site), regs, slow);
    let shell = regs.candidate;
    emit_load_u64(ops, 10, site.header_word(plan.shell.header_word));
    dynasm!(ops ; .arch x64 ; mov [Rq(shell)], r10);
    if site.mode == JitSiteMode::Old {
        // Its one edge is the boilerplate slab, an old cell the isolate's
        // boilerplate table roots.
        super::emit_black_when_marking(ops, context, shell);
    }
    emit_load_u64(ops, 10, plan.shell.map_word);
    dynasm!(ops ; .arch x64 ; mov [Rq(shell) + 8], r10);
    for byte in (16..plan.shell.cell_bytes).step_by(8) {
        dynasm!(ops ; .arch x64 ; mov QWORD [Rq(shell) + byte as i32], 0);
    }
    dynasm!(ops ; .arch x64
        ; mov DWORD [Rq(shell) + plan.shell_length_byte as i32], plan.len as i32
        ; mov DWORD [Rq(shell) + plan.shell_len_byte as i32], plan.len as i32
        ; mov DWORD [Rq(shell) + plan.shell_slab_byte as i32], plan.slab as i32
    );
    emit_load_symbol_u64(
        ops,
        relocations,
        10,
        cage_base,
        RelocationTarget::GcCageBase,
    );
    dynasm!(ops ; .arch x64
        ; mov r11d, plan.slab as i32
        ; add r10, r11
        ; add r10, plan.data_byte as i32
        ; mov [Rq(shell) + plan.shell_data_byte as i32], r10
        ; mov BYTE [Rq(shell) + plan.shell_kind_byte as i32], plan.kind as i8
        ; mov BYTE [Rq(shell) + plan.shell_own_guard_byte as i32], plan.own_guard as i8
    );
    emit_publish(ops, regs);
}

/// Carve `new Array(n)` for the int32 `length` in `1..=plan.max_len`: the
/// shell, then a private holey-double slab of capacity `n` with every hole
/// bit set, both young in one reservation. Any other length, another realm
/// or no room misses before a write. The result is in `regs.candidate`.
pub(crate) fn emit_holey_array(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    context: u8,
    realm: u32,
    cage_base: u64,
    plan: JitHoleyArrayAllocationPlan,
    length: AllocationValue,
    regs: LabRegisters,
    slow: DynamicLabel,
) {
    debug_assert_eq!(regs.size, 11);
    if realm != 0 {
        dynasm!(ops ; .arch x64 ; jmp =>slow);
        return;
    }
    emit_source_realm_guard(ops, context, realm, regs.scratch, slow);
    let shell = regs.candidate;
    let slab = regs.scratch;
    let cell_mask = plan.cell_mask as i32;
    // The length is an int32 in range; its slab holds the element words and
    // one bitmap word per 64 of them.
    super::emit_value(ops, slab, length);
    emit_load_u64(ops, 10, tag::NUMBER_TAG);
    dynasm!(ops ; .arch x64
        ; mov r11, Rq(slab)
        ; and r11, r10
        ; cmp r11, r10
        ; jne =>slow
        ; mov Rd(slab), Rd(slab)
        ; test Rd(slab), Rd(slab)
        ; jz =>slow
        ; cmp Rd(slab), plan.max_len as i32
        ; ja =>slow
        ; lea r11, [Rq(slab) + 63]
        ; shr r11, 6
        ; add r11, Rq(slab)
        ; shl r11, 3
        ; add r11, (plan.data_byte as i32) + cell_mask
        ; and r11, !cell_mask
        ; add r11, plan.shell.cell_bytes as i32
    );
    emit_bump_probe_in(ops, context, ALLOC_WINDOW_LAB_OFFSET, regs, slow);
    dynasm!(ops ; .arch x64 ; lea Rq(slab), [Rq(shell) + plan.shell.cell_bytes as i32]);
    emit_load_u64(ops, 10, plan.shell.header_word);
    dynasm!(ops ; .arch x64 ; mov [Rq(shell)], r10);
    emit_load_u64(ops, 10, plan.shell.map_word);
    dynasm!(ops ; .arch x64 ; mov [Rq(shell) + 8], r10);
    for byte in (16..plan.shell.cell_bytes).step_by(8) {
        dynasm!(ops ; .arch x64 ; mov QWORD [Rq(shell) + byte as i32], 0);
    }
    // The slab header carries its size: the reservation less the shell.
    dynasm!(ops ; .arch x64
        ; mov r10, r11
        ; sub r10, plan.shell.cell_bytes as i32
        ; shl r10, plan.size_shift as i8
    );
    emit_load_u64(ops, 11, plan.slab_header_base);
    dynasm!(ops ; .arch x64
        ; or r10, r11
        ; mov [Rq(slab)], r10
        // Every slab word after the header starts zero: no element, no
        // hole bit, no dirty interval end.
        ; lea r10, [Rq(slab) + 8]
        ; zero:
        ; mov QWORD [r10], 0
        ; add r10, 8
        ; cmp r10, Rq(regs.end)
        ; jb <zero
    );
    super::emit_value(ops, 11, length);
    dynasm!(ops ; .arch x64
        ; mov r11d, r11d
        ; mov [Rq(slab) + plan.capacity_byte as i32], r11d
        ; mov [Rq(slab) + plan.len_byte as i32], r11d
        ; mov [Rq(slab) + plan.hole_count_byte as i32], r11d
        ; mov [Rq(shell) + plan.shell_length_byte as i32], r11d
        ; mov [Rq(shell) + plan.shell_len_byte as i32], r11d
        ; mov [Rq(shell) + plan.shell_capacity_byte as i32], r11d
        ; mov BYTE [Rq(slab) + plan.kind_byte as i32], plan.kind as i8
        ; mov BYTE [Rq(shell) + plan.shell_kind_byte as i32], plan.kind as i8
        ; mov DWORD [Rq(slab) + plan.dirty_start_byte as i32], -1
        // The hole bitmap follows the element words: whole words of ones,
        // then the remainder's low bits.
        ; lea Rq(regs.buffer), [Rq(slab) + r11 * 8 + plan.data_byte as i32]
        ; mov r10, r11
        ; whole:
        ; cmp r10, 64
        ; jb >partial
        ; mov QWORD [Rq(regs.buffer)], -1
        ; add Rq(regs.buffer), 8
        ; sub r10, 64
        ; jmp <whole
        ; partial:
        ; test r10, r10
        ; jz >bitmap
        ; xor r11d, r11d
        ; bits:
        ; sub r10, 1
        ; bts r11, r10
        ; test r10, r10
        ; jnz <bits
        ; mov [Rq(regs.buffer)], r11
        ; bitmap:
    );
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
        ; mov Rq(regs.buffer), [Rq(context) + ALLOC_WINDOW_LAB_OFFSET as i32]
        ; mov [Rq(regs.buffer) + LAB_TOP_OFFSET as i32], Rq(regs.end)
    );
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
    emit_load_u64(
        ops,
        regs.size,
        u64::from(plan.shell.cell_bytes + plan.slab_bytes),
    );
    emit_bump_probe_in(ops, context, lab_offset(site), regs, slow);
    dynasm!(ops ; .arch x64 ; lea Rq(slab), [Rq(shell) + plan.shell.cell_bytes as i32]);
    emit_load_u64(ops, 10, site.header_word(plan.shell.header_word));
    dynasm!(ops ; .arch x64 ; mov [Rq(shell)], r10);
    dynasm!(ops ; .arch x64 ; mov QWORD [Rq(shell) + 8], plan.shell.map_word as i32);
    for byte in (16..plan.shell.cell_bytes).step_by(8) {
        dynasm!(ops ; .arch x64 ; mov QWORD [Rq(shell) + byte as i32], 0);
    }
    emit_load_u64(ops, 10, slab_site.header_word(plan.slab_header_word));
    dynasm!(ops ; .arch x64 ; mov [Rq(slab)], r10);
    if site.mode == JitSiteMode::Old {
        // A tenured literal is carved only numeric: neither cell has an
        // edge but the shell's to its slab, born black beside it.
        super::emit_black_when_marking(ops, context, shell);
        super::emit_black_when_marking(ops, context, slab);
    }
    for byte in (8..plan.slab_bytes).step_by(8) {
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
    for (index, input) in inputs.iter().enumerate() {
        let byte = (plan.data_byte + index as u32 * 8) as i32;
        emit_load_input(ops, *input);
        if plan.bitmap_words == 0 {
            dynasm!(ops ; .arch x64 ; mov [Rq(slab) + byte], r10);
            continue;
        }
        let hole = ops.new_dynamic_label();
        let double = ops.new_dynamic_label();
        let initialized = ops.new_dynamic_label();
        emit_load_u64(ops, 11, VALUE_HOLE);
        dynasm!(ops ; .arch x64 ; cmp r10, r11 ; je =>hole);
        emit_load_u64(ops, 11, tag::NUMBER_TAG);
        dynasm!(ops ; .arch x64
            ; mov Rq(regs.buffer), r10
            ; and Rq(regs.buffer), r11
            ; cmp Rq(regs.buffer), r11
            ; jne =>double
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
            ; mov BYTE [Rq(slab) + plan.kind_byte as i32], 2
            ; =>initialized
        );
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
