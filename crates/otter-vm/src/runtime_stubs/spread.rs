//! Collecting dense Array append for spread syntax and spread calls to intrinsic push.
//!
//! # Contents
//! - `append` copies the iterator's dense own elements into its destination.
//!
//! # Invariants
//! - Spread syntax proves the default iterator and next. A call has already
//!   evaluated its arguments and proves the loaded push intrinsic instead.
//!   Push requires a writable length and a clean indexed prototype chain.
//! - All structural misses precede writes. Reservation may collect only after
//!   the canonical frame and operands are registered. A completed append never replays.
//!
//! # See also
//! - `crate::array::append_plain_dense` owns slab copying and write barriers.

use super::*;

pub(super) extern "C" fn append(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    destination: u64,
    source: u64,
    push: u64,
) -> NativeResultPair {
    let result = append_inner(ctx, safepoint, [destination, source, push]);
    record_alloc_value_stub_result(ctx, result)
}

fn append_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    bits: [u64; 3],
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let values = bits.map(Value::from_abi_bits);
    let (Some(dst), Some(src)) = (values[0].as_array(), values[1].as_array()) else {
        return NativeResultPair::miss();
    };
    let heap = &interp.gc_heap;
    let count = crate::array::len(src, heap);
    let start = crate::array::len(dst, heap);
    let end = start.saturating_add(count);
    if values[2] == Value::boolean(true)
        && (interp.array_index_accessor_protector
            || count > crate::native_abi::NATIVE_TO_JS_MAX_ARGUMENTS
            || !crate::array::length_writable(dst, heap))
    {
        return NativeResultPair::miss();
    }
    let length = Value::number_f64(end as f64);
    if count == 0 {
        return NativeResultPair::success(length);
    }
    if dst == src || !dense_range_is_fast(dst, heap, start, end) {
        return NativeResultPair::miss();
    }
    // SAFETY: this allocating probe's caller publishes its frame recipe and
    // operand homes until the probe returns, including during collection.
    let Ok(roots) = (unsafe { alloc_value_stub_call_roots(ctx, safepoint, values) }) else {
        return NativeResultPair::miss();
    };
    let _guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    match crate::array::append_plain_dense(dst, src, &mut interp.gc_heap, &mut |_| {}) {
        Ok(true) => NativeResultPair::success(length),
        Ok(false) => NativeResultPair::miss(),
        Err(_) => NativeResultPair::out_of_memory(),
    }
}
