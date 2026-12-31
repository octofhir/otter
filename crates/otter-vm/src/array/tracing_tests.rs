//! Compressed array storage edges during read-only and moving root visits.
//!
//! # Contents
//! - An unreachable old owner whose birth scan deliberately omits its slab.
//! - Two real evacuations, with the second reusing the first slab’s retired slot.
//!
//! # Invariants
//! - The old holder has no incoming heap edge and remains unremembered.
//! - The production Array tracer must visit the stale slot without decoding
//!   the new occupant's metadata. Only live allocations are borrowed.
//!
//! # See also
//! - `otter_gc::heap::verification` filters incoming owners before child reads.
//! - `dense_guard::tests` covers moving slabs and indexed snapshot restore.

#![forbid(unsafe_code)]

use super::{ArrayBody, elements};
use crate::heap_read::{CurrentMutation as _, CurrentPayload as _, RootCurrent as _};
use otter_gc::raw::LocalTransfer as _;
use otter_gc::{GcHeap, HandleScope, SafeTraceable, SitePlacement};

/// Inject a missed barrier by omitting only the publication walk. Once
/// armed, both the verifier and the explicit observation use ArrayBody's
/// real walker. The test never makes the holder reachable from another cell.
struct Garbage {
    array: ArrayBody,
    armed: bool,
}

impl SafeTraceable for Garbage {
    const TYPE_TAG: u8 = 0xe9;

    fn trace_slots_safe(&mut self, visitor: &mut otter_gc::BodyTracer<'_>) {
        if self.armed {
            self.array.trace_slots_safe(visitor);
        }
    }
}

#[test]
fn implicit_holes_keep_a_null_slab_across_tracing() {
    let mut array = ArrayBody::default();
    array.set_length(32);
    otter_gc::trace::observe_edges(
        |trace| array.trace_slots_safe(trace),
        |_| panic!("implicit holes have no outgoing edge"),
    );
    assert_eq!(array.length(), 32);
    assert!(array.slab.is_null());
    assert_eq!(array.dense_len(), 0);
    assert_eq!(array.dense_capacity(), 0);
    assert_eq!(array.dense_kind(), elements::DenseElementKind::Empty);
}

#[test]
fn unreferenced_old_array_trace_does_not_read_its_stale_slab() {
    let mut heap = GcHeap::new().expect("fixture heap");
    let slab = elements::alloc_element_slab(
        &mut heap,
        1,
        elements::DenseElementKind::Tagged,
        SitePlacement::Young(0),
        &mut |_| {},
    )
    .expect("young slab");
    let before = slab.offset();
    let mut array = ArrayBody::default();
    array.adopt_slab(slab, &heap);
    let garbage = heap
        .alloc_old_trailing_no_collect(
            Garbage {
                array,
                armed: false,
            },
            0,
            |_, _| {},
        )
        .expect("old garbage holder");
    heap.edit_current(garbage, (), |body, ()| body.armed = true);
    assert!(!crate::heap_read::inspect(&heap, garbage, |pin| pin.is_remembered()));

    let cycles = heap.gc_cycle_counts();
    {
        let scope = HandleScope::new(heap.handle_stack());
        let slab = scope.local(slab, &heap);
        assert!(slab.borrow(&heap).is_young());
        heap.collect_minor_with_roots(&mut |_| {})
            .expect("actual slab evacuation");
        assert_ne!(slab.for_store(&heap).offset(), before);
        slab.read(&heap, |body| assert_eq!(body.capacity(), 1));
    }
    // Only survivor pages change sides. Root a fresh slab as the sole
    // survivor so evacuation must reuse the original slot. Avoid incidental
    // stress collections between the two explicitly counted scavenges.
    heap.set_gc_stress(0, false);
    let replacement = heap
        .try_alloc_inline_storage_no_collect(
            elements::ElementSlabBody::new(9, elements::DenseElementKind::PackedDouble),
            otter_gc::SitePlacement::Young(0),
            elements::ElementInput(elements::SlabInit::Prefix(None)),
        )
        .unwrap_or_else(|_| panic!("fresh nursery must admit replacement"));
    assert_ne!(replacement.offset(), before);
    let scope = HandleScope::new(heap.handle_stack());
    let replacement = scope.local(replacement, &heap);
    heap.collect_minor_with_roots(&mut |_| {})
        .expect("replacement slab evacuation");
    let replacement = replacement.for_store(&heap);
    assert_eq!(replacement.offset(), before);
    assert_eq!(heap.read_payload(replacement, |body| body.capacity()), 9);

    heap.edit_current(garbage, before, |body, before| {
        let mut visits = 0;
        otter_gc::trace::observe_edges(
            |trace| body.trace_slots_safe(trace),
            |edge| {
                visits += 1;
                assert_eq!(edge.offset(), before);
            },
        );
        assert_eq!(visits, 1);
        assert_eq!(
            body.array.dense_capacity(),
            1,
            "trace must not read replacement metadata"
        );
        assert_eq!(body.array.dense_kind(), elements::DenseElementKind::Tagged);
        assert_eq!(body.array.slab.offset(), before);
    });
    assert_eq!(heap.gc_cycle_counts(), (cycles.0 + 2, cycles.1));
}
