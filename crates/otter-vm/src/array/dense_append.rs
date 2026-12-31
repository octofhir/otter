//! Rooted append of a plain dense array into an existing array.
//!
//! # Contents
//! - Structural source admission without numeric element boxing.
//! - One allocation and publication for growth, including representation changes.
//! - Pinned reads of bounded chunks for reused and gapped destinations.
//!
//! # Invariants
//! - Refusal precedes effects; reservation roots both owners and may move them.
//! - Raw copying uses only the reservation's new private slab, never reused
//!   published storage that a concurrent marker could already be reading.
//! - The fresh slab reloads its source roots after admission and before publication.
//! - Tagged copies record slab edges before returning; dense caches and length
//!   publish the initialized prefix without another collection.
//!
//! # See also
//! - `array::reserve_dense_capacity` handles destinations with logical gaps.
//! - [elements::SlabInit::Concat] copies a rooted prefix and suffix in two passes.

#![forbid(unsafe_code)]

use super::{JsArray, Value, dense_growth_capacity, elements, reserve_dense_capacity, store_dense};
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use otter_gc::heap::PendingRoots;

#[cfg(test)]
mod tests;

/// Append `src`'s elements to `dst` when `src` is a plain dense array (no
/// sidecar, no holes, nothing past its dense prefix): one reservation and no
/// intermediate list. `Ok(false)` leaves both untouched.
pub(crate) fn append_plain_dense(
    mut dst: JsArray,
    mut src: JsArray,
    heap: &mut otter_gc::GcHeap,
    external_visit: &mut PendingRoots<'_>,
) -> Result<bool, otter_gc::OutOfMemory> {
    let Some((count, kind, source)) = heap.read_payload(src, |body| {
        let count = body.dense_len();
        if !body.exotic.is_null() || body.length() != count {
            return None;
        }
        if count != 0
            && (body.slab.is_null()
                || elements::read_slab(heap, body.slab, |slab| slab.has_hole_in(0, count)))
        {
            return None;
        }
        Some((count, body.dense_kind(), body.slab))
    }) else {
        return Ok(false);
    };
    if count == 0 {
        return Ok(true);
    }
    let (start, capacity, current, prefix) = heap.read_payload(dst, |body| {
        (
            body.length(),
            body.dense_capacity(),
            body.dense_kind(),
            (body.dense_len() == body.length()).then_some(body.slab),
        )
    });
    let target_len = start.saturating_add(count);
    let target_kind = current.join(kind);
    let mut visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
        external_visit(visitor);
        visitor.handle(&mut src);
    };
    if target_len > capacity
        && let Some(prefix) = prefix
    {
        let grown = dense_growth_capacity(capacity, target_len);
        if current == target_kind && elements::try_extend_young_slab(heap, prefix, grown, current) {
            heap.read_payload(dst, |body| body.dense_cap.set(grown as u32));
        } else {
            let scope = otter_gc::HandleScope::new(heap.handle_stack());
            let owner = scope.local(dst, heap);
            let suffix = scope.local(source, heap);
            let plan = if start == 0 {
                elements::SlabInit::Range {
                    source: suffix,
                    start: 0,
                    count,
                }
            } else {
                elements::SlabInit::Concat {
                    prefix: scope.local(prefix, heap),
                    suffix,
                }
            };
            let slab = elements::alloc_initialized_slab(
                heap,
                grown,
                target_kind,
                otter_gc::SitePlacement::Young(0),
                &mut visit,
                plan,
            )?;
            super::publish_replacement(heap, &owner, &scope.local(slab, heap), target_len);
            return Ok(true);
        }
    } else {
        reserve_dense_capacity(&mut dst, heap, target_len, kind, &mut visit)?;
    }
    // Reservation can relocate the source or replace its backing storage
    // during self-append. Stores below cannot collect. End each read pin
    // before writing, even when the two arrays share a slab.
    let source = heap.read_payload(src, |body| body.slab);
    const CHUNK: usize = 32;
    let mut chunk = [Value::undefined(); CHUNK];
    let mut copied = 0;
    while copied < count {
        let n = (count - copied).min(CHUNK);
        elements::read_slab(heap, source, |slab| {
            let values = slab
                .decoded_words(copied..copied + n)
                .expect("plain dense range");
            for (slot, value) in chunk[..n].iter_mut().zip(values) {
                *slot = value;
            }
        });
        store_dense(heap, dst, &chunk[..n], start + copied, start + copied + n);
        copied += n;
    }
    Ok(true)
}
