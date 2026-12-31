//! Committed dense Array push and unused-result splice entries.
//!
//! # Contents
//! - A bounded receiver/argument span passed to the VM's semantic owner.
//!
//! # Invariants
//! - The initialized span is private outgoing scratch. The dense growing
//!   path roots and forwards its insertion slots in place.
//! - Generated code proved the canonical callable; the VM owns all receiver,
//!   species, descriptor and moving-GC checks and the canonical fallback.
//! - This entry returns only committed success, a JavaScript throw or Fatal.
//!
//! # See also
//! - `otter_vm::RuntimeCall::array_splice_discard` owns the operation.

use otter_vm::{
    Value, VmError,
    native_abi::{CommittedValueError, NativeResultPair},
};

use super::{JitCtx, reentry::committed_value_result};

pub(crate) extern "C" fn jit_array_splice_discard_stub(
    ctx: *mut JitCtx,
    values: *mut Value,
    count: u32,
) -> NativeResultPair {
    array_mutation(ctx, values, count, 1..=6, JitCtx::array_splice_discard)
}

pub(crate) extern "C" fn jit_array_push_many_stub(
    ctx: *mut JitCtx,
    values: *mut Value,
    count: u32,
) -> NativeResultPair {
    array_mutation(ctx, values, count, 3..=9, JitCtx::array_push_many)
}

fn array_mutation(
    ctx: *mut JitCtx,
    values: *mut Value,
    count: u32,
    span: std::ops::RangeInclusive<u32>,
    complete: impl FnOnce(&mut JitCtx, &mut [Value]) -> Result<Value, CommittedValueError>,
) -> NativeResultPair {
    // SAFETY: the generated caller owns a published live native activation.
    let ctx = unsafe { &mut *ctx };
    let result = if !span.contains(&count)
        || values.is_null()
        || !(values as usize).is_multiple_of(std::mem::align_of::<Value>())
    {
        Err(CommittedValueError::Fatal(VmError::InvalidOperand))
    } else {
        // SAFETY: generated code owns count initialized, aligned and
        // unaliased scratch words for this synchronous call.
        let values = unsafe { std::slice::from_raw_parts_mut(values, count as usize) };
        complete(ctx, values)
    };
    committed_value_result(ctx, result)
}
