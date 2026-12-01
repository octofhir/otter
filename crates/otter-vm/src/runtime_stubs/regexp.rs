//! Collecting primitive-subject preparation for RegExp projections.
//!
//! # Contents
//! - Flatten an indirect String for the capture sum or deletion length.
//!
//! # Invariants
//! - The allocating Probe boundary roots both operands and the original
//!   source frame. It re-reads them after the string can move.
//! - Only a primitive indirect subject takes the preparation path.
//!   Coercions and other JavaScript effects belong to the original call.
//! - Flattening changes storage only. A failed projection can still resume
//!   the original source operation without repeating a match's effects.
//!
//! # See also
//! - `crate::regexp_fast` owns matching and its observable commit.

use super::{
    NativeResultPair, RuntimeStubAllocContext, SafepointId, Value, alloc_context_mut,
    alloc_interpreter_mut, alloc_value_stub_call_roots, record_alloc_value_stub_result,
};

pub(super) extern "C" fn capture_length_sum_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    receiver: u64,
    subject: u64,
    unused: u64,
) -> NativeResultPair {
    let values = [receiver, subject, unused].map(Value::from_abi_bits);
    record_alloc_value_stub_result(ctx, flatten_projection::<false>(ctx, safepoint, values))
}

pub(super) extern "C" fn delete_length_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    receiver: u64,
    subject: u64,
    unused: u64,
) -> NativeResultPair {
    let values = [receiver, subject, unused].map(Value::from_abi_bits);
    record_alloc_value_stub_result(ctx, flatten_projection::<true>(ctx, safepoint, values))
}

fn flatten_projection<const DELETE: bool>(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    values: [Value; 3],
) -> NativeResultPair {
    let Some(packet) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(vm) = alloc_interpreter_mut(packet) else {
        return NativeResultPair::miss();
    };
    if values[0].as_regexp().is_none()
        || vm.work_budget().enforces_on_exceedance()
        || (DELETE && !vm.is_pristine_regexp_proved(values[0]))
    {
        return NativeResultPair::miss();
    }
    let Some(subject) = values[1].as_string(&vm.gc_heap) else {
        return NativeResultPair::miss();
    };
    if crate::string::gc_body::contiguous_code_units(&vm.gc_heap, subject.handle()).is_some() {
        return NativeResultPair::miss();
    }
    // SAFETY: the caller installed this node's collecting safepoint and
    // preserves the packet and canonical operands until the probe returns.
    let Ok(roots) = (unsafe { alloc_value_stub_call_roots(packet, safepoint, values) }) else {
        return NativeResultPair::miss();
    };
    let _roots = vm
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    if subject.flatten_in_place(&mut vm.gc_heap).is_err() {
        return NativeResultPair::out_of_memory();
    }
    let receiver = roots.value(0);
    let subject = roots.value(1);
    let result = if DELETE {
        crate::regexp_fast::delete_length_leaf(vm, receiver, subject)
    } else {
        crate::regexp_fast::exec_leaf::<false, true>(vm, receiver, subject)
    };
    result.map_or_else(NativeResultPair::miss, NativeResultPair::success)
}
