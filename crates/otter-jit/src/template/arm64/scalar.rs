//! Scalar value-query/coercion transition emission.
//!
//! # Contents
//! - Prepared address-stable string-cell leaf loads.
//! - Guarded argument reads and derived constructor binding.
//! - Fixed boxed-value fallback to the VM-owned typed scalar boundary.
//! - Normal-result commit and rooted JavaScript-throw routing.
//!
//! # Invariants
//! - Misses reach the scalar boundary before any register commit.
//! - The VM decodes the authoritative operation from function/PC; no opcode,
//!   destination, or register index crosses the ABI.
//! - Once semantic entry begins, the VM returns `Ok(value)` or
//!   `Throw(exception)`. Pre-entry `Fatal` bypasses local JS handlers.
//!
//! # See also
//! - `otter_vm::native_abi::RuntimeCall::scalar_values`

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, aarch64::Assembler, dynasm};
use otter_vm::{JitCompileSnapshot, native_abi as abi};

use super::values::{
    emit_load_reg, emit_load_runtime_stub, emit_load_symbol_u64, emit_load_u64, emit_store_reg,
};
use crate::artifact::relocation::{RelocationCapture, RelocationTarget};
use crate::entry::{Unsupported, VALUE_UNDEFINED};

/// Load one eagerly prepared string or BigInt literal through its traced cell.
pub(super) fn emit_literal(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    byte_pc: u32,
    result: u16,
) -> Result<(), Unsupported> {
    let target = view
        .literal_cells
        .get(&byte_pc)
        .ok_or(Unsupported::OperandShape("prepared literal stable cell"))?;
    emit_load_symbol_u64(
        ops,
        relocations,
        13,
        target.cell_addr as u64,
        RelocationTarget::LiteralCell {
            function_id: view.code_block.id,
            byte_pc,
        },
    );
    dynasm!(ops ; .arch aarch64 ; ldr x9, [x13]);
    emit_store_reg(ops, 9, result)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_scalar_value(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    transitions: &crate::entry::TransitionTable,
    operation: abi::ScalarValueOp,
    result: u16,
    value0: Option<u16>,
    value1: Option<u16>,
    committed_throw: DynamicLabel,
    fatal: DynamicLabel,
) -> Result<(), Unsupported> {
    let slow = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    if matches!(
        operation,
        abi::ScalarValueOp::LoadArgumentsLength | abi::ScalarValueOp::LoadArgumentsElement
    ) {
        if let Some(src) = value0 {
            emit_load_reg(ops, 9, src)?;
        }
        crate::arm64::arguments::emit(ops, 21, value0.map(|_| 9), slow);
        emit_store_reg(ops, 16, result)?;
        dynasm!(ops ; .arch aarch64 ; b =>done);
    }
    // A derived constructor's first `super()` binds its frame's `this`,
    // which still holds the hole; a second binding or any other frame
    // throws in the runtime.
    if let (abi::ScalarValueOp::BindThisValue, Some(src)) = (operation, value0) {
        emit_load_reg(ops, 9, src)?;
        crate::template::arm64::emit_load_u64(ops, 10, crate::entry::VALUE_HOLE);
        dynasm!(ops ; .arch aarch64
            ; ldr x11, [x21, abi::NATIVE_FRAME_THIS_OFFSET]
            ; cmp x11, x10 ; b.ne =>slow
            ; ldrb w11, [x21, abi::NATIVE_FRAME_FLAGS_OFFSET]
            ; tst w11, abi::NativeFrameFlags::DERIVED_CONSTRUCTOR as u32 ; b.eq =>slow
            ; str x9, [x21, abi::NATIVE_FRAME_THIS_OFFSET]);
        emit_store_reg(ops, 9, result)?;
        dynasm!(ops ; .arch aarch64 ; b =>done);
    }
    dynasm!(ops ; .arch aarch64 ; =>slow ; mov x0, x20);
    if let Some(value0) = value0 {
        emit_load_reg(ops, 1, value0)?;
    } else {
        emit_load_u64(ops, 1, VALUE_UNDEFINED);
    }
    if let Some(value1) = value1 {
        emit_load_reg(ops, 2, value1)?;
    } else {
        emit_load_u64(ops, 2, VALUE_UNDEFINED);
    }
    emit_load_runtime_stub(
        ops,
        relocations,
        16,
        transitions.entry(abi::STUB_JIT_SCALAR_VALUE),
        abi::STUB_JIT_SCALAR_VALUE,
    );
    dynasm!(ops
        ; .arch aarch64
        ; blr x16
        ; mov x15, x1
        ; cbz x15, >normal
        ; cmp x15, abi::NativeResultStatus::Throw as u32
        ; b.eq =>committed_throw
        ; b =>fatal
        ; normal:
    );
    emit_store_reg(ops, 0, result)?;
    dynasm!(ops ; .arch aarch64 ; =>done);
    Ok(())
}
