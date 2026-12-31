//! Source identity for boxed semantics from physical and inlined activations.
//!
//! # Contents
//! - Source function/PC from the active safepoint recipe.
//! - Suspended constructor source from its already-known immediate child.
//! - Exact source owner used to borrow one instruction and its operands.
//!
//! # Invariants
//! A published safepoint owns its suspended call PC and logical descendants.
//! The physical frame PC is the exact side-exit resume field. A boundary with
//! no suspended edge uses that canonical frame PC. An active Template helper
//! uses its current PC even if an earlier stage left a source-bearing record. Logical descendants name their
//! own operation without materializing or replaying a caller.
//! Registry borrows end before exclusive VM access, allocation or reentry.
//!
//! # See also
//! `bindings` and `value_ops` validate source opcodes and complete boxed semantics.

#![forbid(unsafe_code)]

use super::RuntimeCall;
use crate::{
    ExecutionContext, Interpreter, VmError,
    native_abi::{Frame, NO_CALL_PC},
};

pub(crate) fn frame_semantic_source(
    vm: &Interpreter,
    context: &ExecutionContext,
    frame: &Frame,
) -> Result<(u32, u32), VmError> {
    frame_semantic_source_at(vm, context, frame, vm.jit_frame_return_pc(frame))
}

/// Resolve the source with a return association already obtained from the
/// canonical frame/request owner.
pub(crate) fn frame_semantic_source_at(
    vm: &Interpreter,
    context: &ExecutionContext,
    frame: &Frame,
    anchor: u64,
) -> Result<(u32, u32), VmError> {
    let Some(record) = vm.jit_anchored_safepoint(frame, anchor)? else {
        return Ok((frame.header.function_id, frame.header.pc));
    };
    if record.inline_frames.is_empty() {
        let pc = vm.jit_frame_source_pc(frame, anchor, Some(&record));
        return Ok((frame.header.function_id, pc));
    }
    if record.call_pc == NO_CALL_PC {
        return Err(VmError::InvalidOperand);
    }
    let source = record.inline_frames.last().ok_or(VmError::InvalidOperand)?;
    let owner = context
        .for_function(source.function_id)
        .map_err(|_| VmError::InvalidOperand)?;
    let function = owner
        .exec_function(source.function_id)
        .ok_or(VmError::InvalidOperand)?;
    let pc = function
        .instruction_at_byte_pc(source.byte_pc)
        .and_then(|pc| u32::try_from(pc).ok())
        .ok_or(VmError::InvalidOperand)?;
    Ok((source.function_id, pc))
}

impl super::BoundSource<'_> {
    pub(super) fn owner(
        &self,
        vm: &Interpreter,
        function_id: u32,
    ) -> Result<std::borrow::Cow<'_, crate::ExecutionContext>, VmError> {
        if function_id == self.bound_function_id {
            return Ok(std::borrow::Cow::Borrowed(&self.context));
        }
        vm.entry_owner(Some(&self.context), function_id)
    }
}

impl RuntimeCall<'_> {
    pub(super) fn semantic_source(&self) -> Result<(u32, u32), VmError> {
        frame_semantic_source(self.vm.get(), &self.source.context, self.frame.get())
    }
}
