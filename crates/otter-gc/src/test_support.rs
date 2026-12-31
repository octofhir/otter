//! Public test-support types for downstream crates.
//!
//! Shared fixtures for allocation, relocation and image tests.
//!
//! # Contents
//!
//! - [`OpaqueLeaf`] — payload-only body with no outgoing
//!   references; type tag [`OPAQUE_LEAF_TAG`].
//! - [`OpaquePair`] — two outgoing references, so pointer-rewriting
//!   paths have something to rewrite; type tag [`OPAQUE_PAIR_TAG`].
//! - [`OpaqueVector`] — a body whose references live in trailing
//!   storage allocated in the same cell; type tag
//!   [`OPAQUE_VECTOR_TAG`].
//!
//! # Invariants
//!
//! - [`OPAQUE_LEAF_TAG`] and [`OPAQUE_PAIR_TAG`] are reserved for these
//!   types. Production GC types must pick different tags.
//! - Heterogeneous fields are strong `Gc<()>` slots, including nulls.
//! - A vector header is private and can only reach a published walk with
//!   exactly its reserved, initialized tail. Pending traces skip that tail.
//!
//! # See also
//!
//! - [`crate::SafeTraceable`] and [`crate::GcHeap`].

#![forbid(unsafe_code)]

use crate::Gc;
use crate::trace::{BodyTracer, SafeTraceable};

/// Reserved `type_tag` for [`OpaqueLeaf`]. Production types
/// must pick a tag distinct from this one.
pub const OPAQUE_LEAF_TAG: u8 = 0xFE;

/// Leaf GC object with no outgoing references. The payload is
/// a single `u64` so the allocation footprint is the GC header
/// (8 B) plus 8 B of payload.
///
/// Intended for downstream tests that need to allocate against
/// a `GcHeap` without re-implementing [`SafeTraceable`].
#[derive(Debug, Clone, Copy)]
pub struct OpaqueLeaf {
    /// Caller-chosen payload — useful as a sentinel value when
    /// asserting which allocations were observed.
    pub payload: u64,
}

impl SafeTraceable for OpaqueLeaf {
    const PARALLEL_TRACE: Option<crate::trace::ParallelTrace<Self>> =
        Some(crate::trace::ParallelTrace::ENABLED);
    crate::image_scalars!(payload; |_body, _tail| {});
    const TYPE_TAG: u8 = OPAQUE_LEAF_TAG;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

/// Reserved `type_tag` for [`OpaquePair`].
pub const OPAQUE_PAIR_TAG: u8 = 0xFD;

/// Two-slot GC object, the smallest body that exercises pointer
/// rewriting: relocation, evacuation, and image restore all have to
/// find both slots through the trace table.
#[derive(Debug, Clone, Copy)]
pub struct OpaquePair {
    /// First outgoing reference.
    pub first: Gc<()>,
    /// Second outgoing reference.
    pub second: Gc<()>,
}

impl SafeTraceable for OpaquePair {
    crate::image_scalars!(first, second; |_body, _tail| {});
    const TYPE_TAG: u8 = OPAQUE_PAIR_TAG;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.nullable_slot(&mut self.first);
        visitor.nullable_slot(&mut self.second);
    }
}

/// Reserved `type_tag` for [`OpaqueVector`].
pub const OPAQUE_VECTOR_TAG: u8 = 0xFC;

/// Body with a variable-length reference array stored in the same cell.
///
/// The elements follow the header field in memory rather than living in
/// a `Vec`, which is what makes the object self-contained: the whole
/// thing is one GC cell, so a page image carries it and a relocation
/// pass can find every slot.
#[derive(Debug)]
#[repr(transparent)]
pub struct OpaqueVector {
    /// Elements in the trailing array.
    len: u32,
}

impl OpaqueVector {
    // A naked header cannot be exposed: safe accessors and the published
    // walk require the matching tail to be in the same allocation.
    fn layout(len: usize) -> (Self, usize) {
        let bytes = len.checked_mul(size_of::<Gc<()>>()).expect("vector size");
        assert!(bytes <= (u32::MAX as usize) - crate::PAGE_SIZE);
        (Self { len: len as u32 }, bytes)
    }

    /// Allocate a zero-filled old vector with space for every edge.
    pub fn allocate_old(
        heap: &mut crate::GcHeap,
        len: usize,
    ) -> Result<crate::Gc<Self>, crate::OutOfMemory> {
        let (body, bytes) = Self::layout(len);
        heap.alloc_variable_with_roots(body, bytes, &mut |_| {})
    }

    /// Keep the leaf rooted until the initializer fills the entire tail.
    pub fn allocate_filled<'scope>(
        heap: &mut crate::GcHeap,
        scope: &'scope crate::HandleScope,
        len: usize,
        leaf: &crate::Local<'_, OpaqueLeaf>,
    ) -> Result<crate::Local<'scope, Self>, crate::OutOfMemory> {
        assert!(scope.belongs_to(heap), "foreign handle scope");
        let _ = leaf.borrow(heap);
        let (body, _) = Self::layout(len);
        let vector = heap.alloc_inline_units(
            body,
            len,
            crate::heap::SitePlacement::Young(0),
            &mut |_| {},
            |slots: &mut [u32], _| slots.fill(Gc::from_local(leaf).offset()),
        )?;
        Ok(scope.local(vector))
    }

    /// Elements in the trailing array.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// Whether the array is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl crate::trace::Resident<'_, OpaqueVector> {
    /// Read a slot under the same heap pin that proves the physical tail.
    /// An out-of-range index panics even when the cell has alignment padding.
    #[must_use]
    pub fn get(&self, index: usize) -> Gc<()> {
        self.handles()[index]
    }
}

impl SafeTraceable for OpaqueVector {
    const PARALLEL_TRACE: Option<crate::trace::ParallelTrace<Self>> =
        Some(crate::trace::ParallelTrace::ENABLED);
    crate::image_scalars!(len; |body, tail| {
        use crate::trace::ImageScalar;
        body.handles().write_image_at(tail, 0);
    });
    const TYPE_TAG: u8 = OPAQUE_VECTOR_TAG;
    const WORD_TRACE: Option<crate::trace::WordTrace<Self>> =
        Some(crate::trace::WordTrace::handles(Self::len));

    // Only the published cell grants a tail. The fixed body never owns edges.
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::body_tracer;

    #[test]
    fn pending_vector_never_visits_unallocated_elements() {
        let (mut pending, _) = OpaqueVector::layout(1024);
        pending.trace_pending_slots_safe(&mut body_tracer(&mut |_| panic!("no tail yet")));
    }

    #[test]
    #[should_panic(expected = "index out of bounds")]
    fn vector_does_not_publish_padding_as_an_edge() {
        let mut heap = crate::GcHeap::new().unwrap();
        let vector = OpaqueVector::allocate_old(&mut heap, 2).unwrap();
        heap.borrow_current(vector)
            .read_resident(|body| body.get(2));
    }
}
