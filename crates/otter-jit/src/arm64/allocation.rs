//! Generated allocation shared by the AArch64 tiers.
//!
//! # Contents
//! - [`emit_create_context`]: `CreateContext` carved from a
//!   [`otter_vm::jit::JitContextAllocationPlan`].
//! - [`emit_copy_context`]: `CopyContext` carved from the live source cell.
//! - [`emit_closure`]: `MakeClosure` / `MakeFunction` carved from a
//!   [`otter_vm::jit::JitClosureAllocationPlan`].
//! - [`emit_bigint64`]: a one-digit BigInt carved from an `i64`.
//! - [`emit_grow_tagged_slab`]: an Array's grown tagged element storage.
//!
//! - Dynamic callee receivers use the VM-owned current family preparation.
//!
//! # Invariants
//! - A carve reads the linear allocation buffer through the entry context's
//!   allocation window. A disabled window names an empty buffer whose bump
//!   always misses. A known size can use an immediate add after the paired
//!   bounds load. The old window supplies the birth color for its mark phase.
//! - Every word of a cell is written before the bump cursor is published,
//!   and nothing between the bump probe and the publication can collect.
//! - A miss branches before any effect, with the caller's input registers
//!   and every register outside the documented clobber set intact.
//! - Allocation clients use declared temporaries and explicit value recipes;
//!   their candidates remain separate from the committed result.
//! - Fresh young cells need no initializing barrier. Old initializers either
//!   know their targets are live or pass their edges through the caller's
//!   barrier. Publication fences an old cell while the marker can read it.
//!
//! # See also
//! - `otter_vm::context` — the context body and its initialization contract.
//! - `otter_gc::heap` — the Rust-side buffer bump these carves mirror.

use crate::allocation::{AllocationValue, LabRegisters};
use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, aarch64::Assembler, dynasm};
use otter_vm::JitCompileSnapshot;
use otter_vm::jit::{
    JIT_CLOSURE_CELL_BYTES, JIT_CLOSURE_MAP_RARE_WORD, JIT_YOUNG_CLOSURE_HEADER_WORD,
    JIT_YOUNG_CONTEXT_HEADER_WORD, JitClosureAllocationPlan, JitContextAllocationPlan,
};

use crate::entry::{ALLOC_WINDOW_LAB_OFFSET, LAB_LIMIT_OFFSET, LAB_TOP_OFFSET, VALUE_UNDEFINED};
use crate::template::arm64::values::{CellTest, emit_cell_test, emit_load_u64};

mod receiver_dynamic;
pub(crate) use receiver_dynamic::{
    emit_dynamic_construct_receiver, emit_planned_construct_receiver,
};

mod string;
pub(crate) use string::{
    emit_concat, emit_latin1_packet, emit_latin1_view, emit_reuse_latin1_tail,
    emit_substring_latin1,
};

mod bigint;
pub(crate) use bigint::{emit_bigint64, emit_unbox_bigint64};

mod empty;
pub(crate) use empty::{emit_empty_literal, emit_length_array};
mod regexp;
pub(crate) use regexp::emit_regexp_literal;
mod slab;
pub(crate) use slab::{emit_grow_tagged_slab, emit_seed_packed_slab};
mod literal;
pub(crate) use literal::{emit_array_literal, emit_boilerplate_array, emit_object_literal};

/// Probe one bounded aligned cell in the nursery buffer; miss precedes
/// every write.
fn emit_bump_probe(
    ops: &mut Assembler,
    context_register: u8,
    regs: LabRegisters,
    slow: DynamicLabel,
) {
    emit_bump_probe_in(ops, context_register, ALLOC_WINDOW_LAB_OFFSET, regs, slow);
}

/// [`emit_bump_probe`] in the buffer the window holds at `lab_offset`.
fn emit_bump_probe_in(
    ops: &mut Assembler,
    context_register: u8,
    lab_offset: u32,
    regs: LabRegisters,
    slow: DynamicLabel,
) {
    emit_bump_bounds(ops, context_register, lab_offset, regs, None, slow);
}

/// Bump a statically sized aligned cell, fitting its size into an immediate
/// where this instruction set permits it.
fn emit_fixed_bump(
    ops: &mut Assembler,
    context_register: u8,
    lab_offset: u32,
    regs: LabRegisters,
    bytes: u32,
    slow: DynamicLabel,
) {
    let fixed = (bytes <= 4095).then_some(bytes);
    if fixed.is_none() {
        emit_load_u64(ops, regs.size, u64::from(bytes));
    }
    emit_bump_bounds(ops, context_register, lab_offset, regs, fixed, slow);
}

fn emit_bump_bounds(
    ops: &mut Assembler,
    context_register: u8,
    lab_offset: u32,
    regs: LabRegisters,
    fixed: Option<u32>,
    slow: DynamicLabel,
) {
    let LabRegisters {
        buffer,
        candidate,
        end,
        scratch,
        size,
    } = regs;
    let registers = [buffer, candidate, end, scratch, size];
    debug_assert!(registers.iter().enumerate().all(|(index, register)| {
        !registers[..index].contains(register) && *register != context_register
    }));
    dynasm!(ops
        ; .arch aarch64
        ; ldr X(buffer), [X(context_register), lab_offset]
        ; ldp X(candidate), X(scratch), [X(buffer), LAB_TOP_OFFSET as i32]);
    const { assert!(LAB_LIMIT_OFFSET == LAB_TOP_OFFSET + 8) };
    if let Some(bytes) = fixed {
        dynasm!(ops ; .arch aarch64 ; add XSP(end), XSP(candidate), bytes);
    } else {
        dynasm!(ops ; .arch aarch64 ; add X(end), X(candidate), X(size));
    }
    dynasm!(ops ; .arch aarch64
        ; cmp X(end), X(scratch)
        ; b.hi =>slow
    );
}

/// Merge the old window's birth color into the full header in x16.
/// Its initialization must be followed by the old publication rule.
fn emit_merge_birth_mask(ops: &mut Assembler, buffer: u8, old: bool) {
    if old {
        let mask = crate::entry::LAB_BIRTH_MASK_OFFSET;
        dynasm!(ops ; .arch aarch64 ; ldr x17, [X(buffer), mask] ; orr x16, x16, x17);
    }
}

/// Publish an initialized literal or string, fencing an old result before
/// another store can expose it to the concurrent marker. A carve cannot cross
/// a change of marking phase, so its window has the same mask as at birth.
fn emit_publish_placed(ops: &mut Assembler, regs: LabRegisters, old: bool) {
    emit_publish(ops, regs);
    if old {
        let mask = crate::entry::LAB_BIRTH_MASK_OFFSET;
        dynasm!(ops ; .arch aarch64
            ; ldr x16, [X(regs.buffer), mask] ; cbz x16, >published
            ; dmb ishst
            ; published:);
    }
}

/// Publish the fully initialized cell; candidate survives. The heap derives
/// the allocated bytes from the buffer's progress.
fn emit_publish(ops: &mut Assembler, regs: LabRegisters) {
    let LabRegisters { buffer, end, .. } = regs;
    dynasm!(ops ; .arch aarch64 ; str X(end), [X(buffer), LAB_TOP_OFFSET]);
}

mod context;
pub(crate) use context::{emit_copy_context, emit_create_context};
mod closure;
pub(crate) use closure::emit_closure;

/// Read one explicit value without allocating or changing any other register.
pub(crate) fn emit_value(ops: &mut Assembler, destination: u8, value: AllocationValue) {
    match value {
        AllocationValue::Constant(bits) => emit_load_u64(ops, destination, bits),
        AllocationValue::Register(register) => {
            dynasm!(ops ; .arch aarch64 ; mov X(destination), X(register));
        }
        AllocationValue::StackByte(byte) if byte <= 32760 && byte.is_multiple_of(8) => {
            dynasm!(ops ; .arch aarch64 ; ldr X(destination), [sp, byte]);
        }
        AllocationValue::StackByte(byte) => {
            emit_load_u64(ops, destination, u64::from(byte));
            dynasm!(ops ; .arch aarch64 ; add XSP(destination), sp, X(destination) ; ldr X(destination), [X(destination)]);
        }
        AllocationValue::StackInt32(byte) => {
            if byte <= 16380 && byte.is_multiple_of(4) {
                dynasm!(ops ; .arch aarch64 ; ldr W(destination), [sp, byte]);
            } else {
                emit_load_u64(ops, destination, u64::from(byte));
                dynasm!(ops ; .arch aarch64
                    ; add XSP(destination), sp, X(destination) ; ldr W(destination), [X(destination)]);
            }
            crate::template::arm64::values::emit_box_int32(ops, destination, 16);
        }
    }
}

fn validate_inputs(regs: LabRegisters, values: &[AllocationValue]) {
    for value in values {
        if let AllocationValue::Register(register) = value {
            assert!(
                ![
                    regs.buffer,
                    regs.candidate,
                    regs.end,
                    regs.scratch,
                    regs.size
                ]
                .contains(register)
            );
        }
    }
}

/// Publish the actual own DerivedThis identity after complete context allocation.
/// The immutable plan proves the descriptor; the frame check excludes inline
/// descendants and ordinary calls. No heap read, safepoint or barrier occurs.
pub(crate) fn emit_publish_derived_this_context(
    ops: &mut Assembler,
    frame: u8,
    result: u8,
    source_function_id: u32,
    scratch: [u8; 2],
) {
    use otter_vm::native_abi as abi;
    debug_assert!(!scratch.contains(&result) && !scratch.contains(&frame));
    let [a, b] = scratch;
    let done = ops.new_dynamic_label();
    dynasm!(ops ; .arch aarch64
        ; ldrb W(a), [X(frame), crate::entry::NATIVE_FRAME_FLAGS_OFFSET]
        ; tst W(a), u32::from(abi::NativeFrameFlags::DERIVED_CONSTRUCTOR)
        ; b.eq =>done
        ; ldr W(a), [X(frame)]);
    emit_load_u64(ops, b, u64::from(source_function_id));
    dynasm!(ops ; .arch aarch64 ; cmp W(a), W(b) ; b.ne =>done
        ; str W(result), [X(frame), abi::NATIVE_FRAME_DERIVED_THIS_CONTEXT_OFFSET]
        ; =>done);
}

mod group;
pub(crate) use group::emit_fixed_group;
