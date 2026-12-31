//! Generated allocation shared by the x86-64 tiers.
//!
//! # Contents
//! - [`emit_create_context`]: `CreateContext` carved from a
//!   [`otter_vm::jit::JitContextAllocationPlan`].
//! - [`emit_copy_context`]: `CopyContext` carved from the live source cell.
//! - [`emit_closure`]: `MakeClosure` / `MakeFunction` carved from a
//!   [`otter_vm::jit::JitClosureAllocationPlan`].
//! - [`emit_bigint64`]: a one-digit BigInt carved from an `i64`.
//! - [`emit_grow_tagged_slab`]: an Array's grown tagged element storage.
//! - Empty/static literal shells and dense slabs use the same LAB probe.
//! - Constructor receivers prove their live finalized family and current
//!   prototype, then use the shared LAB owner before callee publication.
//! - Dynamic callee prefixes consult the same VM-owned preparation proof.
//!
//! # Invariants
//! - `r15` holds the entry context. A carve reads the linear allocation
//!   buffer through its allocation window; a disabled window names an empty
//!   buffer whose bump always misses. The old window supplies the birth
//!   color for its mark phase.
//! - Every word of a cell is written before the bump cursor is published,
//!   and nothing between the bump probe and the publication can collect.
//! - Context/closure misses precede effects and clobber only declared temporaries.
//! - Receiver misses preserve `rsi`/`rcx` and return undefined/zero in
//!   `rax`/`rdx`; their profile counters remain observable. Literal misses
//!   clobber only their declared recipe and reserved scratch registers.
//! - Fresh young cells need no initializing barrier. Old initializers either
//!   know their targets are live or pass their edges through the caller's
//!   barrier. x86 stores publish initialized old cells in program order.
//! - Literal candidates use four allocator-declared temporaries; reserved
//!   r10/r11 and XMM15 own value initialization, never an early result.
//!
//! # See also
//! - `crate::arm64::allocation` — the peer AArch64 carves.
//! - `otter_vm::context` — the context body and its initialization contract.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
use otter_vm::JitCompileSnapshot;
use otter_vm::jit::{
    JIT_CLOSURE_CELL_BYTES, JIT_CLOSURE_MAP_RARE_WORD, JIT_CONTEXT_HAS_EXTENSION_BIT,
    JIT_INLINE_CONTEXT_MAX_WORDS, JIT_YOUNG_CLOSURE_HEADER_WORD, JIT_YOUNG_CONTEXT_HEADER_WORD,
    JitClosureAllocationPlan, JitContextAllocationPlan,
};

use crate::allocation::{AllocationValue, LabRegisters};

use crate::entry::{ALLOC_WINDOW_LAB_OFFSET, LAB_LIMIT_OFFSET, LAB_TOP_OFFSET, VALUE_UNDEFINED};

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
mod receiver;
pub(crate) use receiver::{
    emit_receiver_bump, emit_receiver_candidate_probe, emit_receiver_guards, emit_receiver_init,
    emit_receiver_probe, emit_receiver_publication_effect,
};

#[cfg(test)]
#[path = "allocation/tests.rs"]
mod tests;

/// Probe a declared bounded cell in the nursery buffer. The limit miss
/// precedes every heap write.
fn emit_bump_probe(ops: &mut Assembler, context: u8, regs: LabRegisters, slow: DynamicLabel) {
    emit_bump_probe_in(ops, context, ALLOC_WINDOW_LAB_OFFSET, regs, slow);
}

/// [`emit_bump_probe`] in the buffer the window holds at `lab_offset`.
fn emit_bump_probe_in(
    ops: &mut Assembler,
    context: u8,
    lab_offset: u32,
    regs: LabRegisters,
    slow: DynamicLabel,
) {
    emit_bump_bounds(ops, context, lab_offset, regs, None, slow);
}

/// Bump a statically sized aligned cell, fitting its size into an immediate
/// where this instruction set permits it.
fn emit_fixed_bump(
    ops: &mut Assembler,
    context: u8,
    lab_offset: u32,
    regs: LabRegisters,
    bytes: u32,
    slow: DynamicLabel,
) {
    debug_assert!(i32::try_from(bytes).is_ok());
    emit_bump_bounds(ops, context, lab_offset, regs, Some(bytes), slow);
}

fn emit_bump_bounds(
    ops: &mut Assembler,
    context: u8,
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
        !registers[..index].contains(register) && *register != context
    }));
    dynasm!(ops ; .arch x64
        ; mov Rq(buffer), [Rq(context) + lab_offset as i32]
        ; mov Rq(candidate), [Rq(buffer) + LAB_TOP_OFFSET as i32]
    );
    if let Some(bytes) = fixed {
        dynasm!(ops ; .arch x64 ; lea Rq(end), [Rq(candidate) + bytes as i32]);
    } else {
        dynasm!(ops ; .arch x64 ; lea Rq(end), [Rq(candidate) + Rq(size)]);
    }
    dynasm!(ops ; .arch x64
        ; cmp Rq(end), [Rq(buffer) + LAB_LIMIT_OFFSET as i32]
        ; ja =>slow
    );
}

/// Publish the fully initialized cell; candidate survives. The heap derives
/// the allocated bytes from the buffer's progress.
fn emit_publish(ops: &mut Assembler, regs: LabRegisters) {
    dynasm!(ops ; .arch x64 ; mov [Rq(regs.buffer) + LAB_TOP_OFFSET as i32], Rq(regs.end));
}

mod context;
pub(crate) use context::{emit_copy_context, emit_create_context};
mod closure;
pub(crate) use closure::emit_closure;

/// Merge the old window's birth color into the full header in r10.
fn emit_merge_birth_mask(ops: &mut Assembler, buffer: u8, old: bool) {
    if old {
        let mask = crate::entry::LAB_BIRTH_MASK_OFFSET as i32;
        dynasm!(ops ; .arch x64 ; or r10, [Rq(buffer) + mask]);
    }
}

/// Read one explicit value without allocating or changing any other register.
pub(crate) fn emit_value(ops: &mut Assembler, destination: u8, value: AllocationValue) {
    match value {
        AllocationValue::Constant(bits) => {
            crate::x86_64::values::emit_load_u64(ops, destination, bits)
        }
        AllocationValue::Register(register) => {
            dynasm!(ops ; .arch x64 ; mov Rq(destination), Rq(register));
        }
        AllocationValue::StackByte(byte) => {
            let byte = i32::try_from(byte).expect("validated canonical allocation input offset");
            dynasm!(ops ; .arch x64 ; mov Rq(destination), [rsp + byte]);
        }
        AllocationValue::StackInt32(byte) => {
            let byte = i32::try_from(byte).expect("validated canonical Int32 offset");
            dynasm!(ops ; .arch x64 ; mov Rd(destination), [rsp + byte]);
            crate::x86_64::values::emit_box_int32(ops, destination, destination, 10);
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

/// Publish the exact initialized own DerivedThis context identity. The VM plan
/// proves the scope; the physical-frame guards exclude inline/ordinary clients.
/// Both declared scratch registers and flags are dead here; result is preserved.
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
    dynasm!(ops ; .arch x64
        ; test BYTE [Rq(frame) + crate::entry::NATIVE_FRAME_FLAGS_OFFSET as i32],
            abi::NativeFrameFlags::DERIVED_CONSTRUCTOR as i8
        ; jz =>done
        ; mov Rd(a), [Rq(frame)]
        ; mov Rd(b), source_function_id as i32
        ; cmp Rd(a), Rd(b) ; jne =>done
        ; mov DWORD [Rq(frame) + abi::NATIVE_FRAME_DERIVED_THIS_CONTEXT_OFFSET as i32], Rd(result)
        ; =>done);
}

mod group;
pub(crate) use group::emit_fixed_group;
