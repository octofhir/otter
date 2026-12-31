//! Explicit lexical closure initialization on the shared LAB.
//!
//! # Contents
//! - Source template with one header for lookup flags, lexical slots and identity.
//!
//! # Invariants
//! - The encoder never reads physical-frame lexical bindings.
//! - Source context identity is proved before carving; a new identity enters
//!   the common VM allocation owner and fires subscribers before publication.
//! - All misses precede effects; every payload word precedes publication.
//! - Only declared LAB temporaries change; the caller commits the result late.
//!
//! # See also
//! - `otter_vm::function_ops` owns the common allocating semantic kernel.
//! - `super::context` owns the shared context-input guard.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_closure(
    ops: &mut Assembler,
    relocations: &mut crate::artifact::relocation::RelocationCapture,
    view: &JitCompileSnapshot,
    plan: JitClosureAllocationPlan,
    context: u8,
    values: [AllocationValue; 3],
    regs: LabRegisters,
    slow: DynamicLabel,
) {
    validate_inputs(regs, &values);
    super::context::emit_context_guard(ops, view, values[0], regs, true, slow);
    if plan.context_cell != 0 {
        let accepted = ops.new_dynamic_label();
        let target = crate::artifact::relocation::RelocationTarget::ClosureContextCell {
            function_id: plan.function_id(),
        };
        crate::x86_64::values::emit_load_symbol_u64(
            ops,
            relocations,
            regs.scratch,
            plan.context_cell,
            target,
        );
        dynasm!(ops ; .arch x64 ; mov Rq(regs.scratch), [Rq(regs.scratch)]);
        crate::x86_64::values::emit_load_u64(ops, regs.buffer, VALUE_UNDEFINED);
        dynasm!(ops ; .arch x64 ; cmp Rq(regs.scratch), Rq(regs.buffer) ; je =>accepted);
        emit_value(ops, regs.buffer, values[0]);
        dynasm!(ops ; .arch x64 ; cmp Rq(regs.scratch), Rq(regs.buffer) ; jne =>slow ; =>accepted);
    }
    let layout = view.closure_call_layout;
    let base_bytes = JIT_CLOSURE_CELL_BYTES + if plan.binds_this() { 8 } else { 0 };
    crate::x86_64::values::emit_load_u64(ops, regs.size, u64::from(base_bytes));
    if plan.binds_this() {
        let sized = ops.new_dynamic_label();
        emit_value(ops, regs.scratch, values[2]);
        crate::x86_64::values::emit_load_u64(ops, regs.buffer, VALUE_UNDEFINED);
        dynasm!(ops ; .arch x64 ; cmp Rq(regs.scratch), Rq(regs.buffer) ; je =>sized ; add Rq(regs.size), 8 ; =>sized);
    }
    emit_bump_probe(ops, context, regs, slow);
    dynasm!(ops ; .arch x64 ; mov Rq(regs.scratch), Rq(regs.size) ; shl Rq(regs.scratch), 32 ; or Rq(regs.scratch), JIT_YOUNG_CLOSURE_HEADER_WORD as i32 ; mov [Rq(regs.candidate)], Rq(regs.scratch));
    crate::x86_64::values::emit_load_u64(ops, regs.scratch, plan.call_word());
    dynasm!(ops ; .arch x64 ; mov [Rq(regs.candidate) + layout.function_id_byte as i32], Rq(regs.scratch));
    if plan.binds_this() {
        let ready = ops.new_dynamic_label();
        dynasm!(ops ; .arch x64 ; cmp Rq(regs.size), (JIT_CLOSURE_CELL_BYTES + 8) as i32 ; je =>ready);
        crate::x86_64::values::emit_load_u64(
            ops,
            regs.scratch,
            plan.call_word() | JitClosureAllocationPlan::bound_new_target_word(),
        );
        dynasm!(ops ; .arch x64 ; mov [Rq(regs.candidate) + layout.function_id_byte as i32], Rq(regs.scratch));
        emit_value(ops, regs.scratch, values[2]);
        dynasm!(ops ; .arch x64 ; mov [Rq(regs.candidate) + layout.bound_new_target_byte as i32], Rq(regs.scratch) ; =>ready);
        emit_value(ops, regs.scratch, values[1]);
        dynasm!(ops ; .arch x64 ; mov [Rq(regs.candidate) + layout.bound_this_byte as i32], Rq(regs.scratch));
    }
    emit_value(ops, regs.scratch, values[0]);
    dynasm!(ops ; .arch x64 ; mov [Rq(regs.candidate) + layout.context_byte as i32], Rq(regs.scratch) ; mov QWORD [Rq(regs.candidate) + layout.map_byte as i32], JIT_CLOSURE_MAP_RARE_WORD as i32);
    emit_publish(ops, regs);
}
