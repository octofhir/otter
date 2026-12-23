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
//!
//! # See also
//!
//! - [`crate::SafeTraceable`] and [`crate::GcHeap`].

use crate::trace::{BodyTracer, SafeTraceable};

/// Reserved `type_tag` for [`OpaqueLeaf`]. Production types
/// must pick a tag distinct from this one.
pub const OPAQUE_LEAF_TAG: u8 = 0xFE;

/// Leaf GC object with no outgoing references. The payload is
/// a single `u64` so the allocation footprint is the GC header
/// (8 B) plus 8 B of payload.
///
/// Intended for downstream tests that need to allocate against
/// a `GcHeap` without re-implementing [`SafeTraceable`] (which
/// would require lifting their own `forbid(unsafe_code)`).
#[derive(Debug, Clone, Copy)]
pub struct OpaqueLeaf {
    /// Caller-chosen payload — useful as a sentinel value when
    /// asserting which allocations were observed.
    pub payload: u64,
}

impl SafeTraceable for OpaqueLeaf {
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
    pub first: crate::compressed::RawGc,
    /// Second outgoing reference.
    pub second: crate::compressed::RawGc,
}

impl SafeTraceable for OpaquePair {
    const TYPE_TAG: u8 = OPAQUE_PAIR_TAG;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        // SAFETY: both words are nullable compressed edges.
        unsafe {
            visitor.compressed(&mut self.first);
            visitor.compressed(&mut self.second);
        }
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
pub struct OpaqueVector {
    /// Elements in the trailing array.
    len: u32,
}

impl OpaqueVector {
    // A naked header cannot be exposed: safe accessors and the published
    // walk require the matching tail to be in the same allocation.
    fn layout(len: usize) -> (Self, usize) {
        let bytes = len
            .checked_mul(size_of::<crate::compressed::RawGc>())
            .expect("vector size");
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
    pub fn allocate_filled(
        heap: &mut crate::GcHeap,
        len: usize,
        leaf: crate::Gc<OpaqueLeaf>,
    ) -> Result<crate::Gc<Self>, crate::OutOfMemory> {
        let (body, bytes) = Self::layout(len);
        let scope = crate::HandleScope::new(heap.handle_stack());
        let leaf = scope.local(leaf);
        heap.alloc_trailing_with_roots_initialized(body, bytes, &mut |_| {}, |body| {
            let raw = leaf.get().raw();
            for index in 0..len {
                body.set(index, raw);
            }
        })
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

    fn elements_mut(&mut self) -> *mut crate::compressed::RawGc {
        std::ptr::from_mut(self).wrapping_add(1).cast()
    }

    /// Read element `index`.
    ///
    /// # Panics
    /// If `index` is out of range.
    #[must_use]
    pub fn get(&self, index: usize) -> crate::compressed::RawGc {
        assert!(index < self.len(), "index out of range");
        // SAFETY: bounds checked above; the array is live for `len`.
        unsafe {
            *std::ptr::from_ref(self)
                .add(1)
                .cast::<crate::compressed::RawGc>()
                .add(index)
        }
    }

    /// Write element `index`.
    ///
    /// # Panics
    /// If `index` is out of range.
    pub fn set(&mut self, index: usize, value: crate::compressed::RawGc) {
        assert!(index < self.len(), "index out of range");
        // SAFETY: bounds checked above; the array is live for `len`.
        unsafe { *self.elements_mut().add(index) = value };
    }
}

impl SafeTraceable for OpaqueVector {
    const TYPE_TAG: u8 = OPAQUE_VECTOR_TAG;

    /// The trailing array lives in the heap cell, not in this body, so a
    /// pending copy on the stack has nothing to trace.
    fn trace_pending_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        // SAFETY: only the in-heap walk reaches this method. The allocator
        // reserves and initializes exactly len compressed elements.
        let base = self.elements_mut();
        for index in 0..self.len() {
            unsafe { visitor.compressed(&mut *base.add(index)) };
        }
    }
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
    fn published_vector_visits_every_element() {
        let mut heap = crate::GcHeap::new().unwrap();
        let vector = OpaqueVector::allocate_old(&mut heap, 8).unwrap();
        let mut seen = 0;
        heap.with_payload(vector, |body| {
            body.trace_slots_safe(&mut body_tracer(&mut |_| seen += 1))
        });
        assert_eq!(seen, 8);
    }
}
