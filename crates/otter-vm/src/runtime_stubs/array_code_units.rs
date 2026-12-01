//! Grow a dense Array and append a bounded span of immutable string units.
//!
//! # Contents
//! - Decode the generated append's boxed source span and publish its roots.
//! - Copy just that UTF-16 range before reserving the Array's storage.
//!
//! # Invariants
//! Guard and capacity refusals occur before any element is published. Only
//! immediate units survive the reservation, and the frame's roots remain
//! visible throughout any collection. The generated caller accounts for
//! each completed iteration from the returned count.
//!
//! # See also
//! - `crate::array::append_code_units` owns dense slab publication.
//! - `crate::string::gc_body::copy_to_utf16` reads a flat or indirect range.

use super::{
    AllocValueStub, NativeResultPair, RuntimeStubAllocContext, SafepointId, Value,
    alloc_context_mut, alloc_interpreter_mut, alloc_value_stub_call_roots,
    record_alloc_value_stub_result,
};
use crate::jit::{
    STRING_CHAR_SPAN_MASK, STRING_CHAR_SPAN_MAX, STRING_CHAR_SPAN_MAX_INDEX, STRING_CHAR_SPAN_SHIFT,
};
use crate::native_abi::STUB_ARRAY_APPEND_CODE_UNITS;

pub(super) const ENTRY: AllocValueStub = AllocValueStub {
    descriptor: STUB_ARRAY_APPEND_CODE_UNITS,
    entry: Some(append),
};

extern "C" fn append(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    array_bits: u64,
    string_bits: u64,
    span_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        append_inner(ctx, safepoint, array_bits, string_bits, span_bits),
    )
}

fn append_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    array_bits: u64,
    string_bits: u64,
    span_bits: u64,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    if interp.array_index_accessor_protector {
        return NativeResultPair::miss();
    }
    let span = Value::from_abi_bits(span_bits);
    let Some(word) = span.as_i32().map(|value| value as u32) else {
        return NativeResultPair::miss();
    };
    let start = word >> STRING_CHAR_SPAN_SHIFT;
    let count = word & STRING_CHAR_SPAN_MASK;
    if !(1..=STRING_CHAR_SPAN_MAX).contains(&count) || start >= STRING_CHAR_SPAN_MAX_INDEX {
        return NativeResultPair::miss();
    }
    // SAFETY: the current generated call keeps its frame and root recipe
    // published until this synchronous entry returns.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(array_bits),
                Value::from_abi_bits(string_bits),
                span,
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let (Some(array), Some(string)) = (
        roots.value(0).as_array(),
        roots.value(1).as_string(&interp.gc_heap),
    ) else {
        return NativeResultPair::miss();
    };
    if start + count > string.len() {
        return NativeResultPair::miss();
    }
    let mut units = [0; STRING_CHAR_SPAN_MAX as usize];
    let units = &mut units[..count as usize];
    crate::string::gc_body::copy_to_utf16(string.handle(), start, units);
    let _roots = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    match crate::array::append_code_units(array, &mut interp.gc_heap, units, &mut |_| {}) {
        Some(Ok(())) => NativeResultPair::success(Value::number_i32(count as i32)),
        Some(Err(_)) => NativeResultPair::out_of_memory(),
        None => NativeResultPair::miss(),
    }
}
