//! A body's trailing array belongs to its heap cell, not to the body.
//!
//! `alloc_variable_with_roots` copies a stack-resident payload into a fresh
//! cell. If the heap cap forces a collection first, that payload has to be
//! traced while it is still on the stack — and at that moment its trailing
//! array does not exist. Tracing it the ordinary way walks `count` words past
//! the payload, straight into the caller's frame, and hands whatever is there
//! to the collector as root slots.
//!
//! `trace_pending_slots_safe` is the answer: a body with a trailing array traces
//! nothing in its pending form. These tests hold that contract.

#![forbid(unsafe_code)]

use otter_gc::test_support::{OpaqueLeaf, OpaqueVector};
use otter_gc::{BodyTracer, EmptyRoots, GcHeap, HandleScope, OutOfMemory};

#[test]
fn a_cap_triggered_collection_during_a_variable_allocation_is_survivable() {
    // A cap small enough that the allocation below overruns it, so the
    // allocation collects with the pending payload as a root — the exact
    // shape that used to walk the stack.
    let mut heap = GcHeap::with_max_heap_bytes(128 * 1024).expect("heap");
    let mut allocations = 0usize;
    // Elements enough that a stack walk of that many words would leave the
    // frame; repeated until the cap forces at least one collection.
    for _ in 0..64 {
        let elements = 4096;
        match OpaqueVector::allocate_old(&mut heap, elements) {
            Ok(_) => allocations += 1,
            Err(OutOfMemory::HeapCapExceeded { .. }) => break,
            Err(other) => panic!("unexpected allocation failure: {other:?}"),
        }
    }
    assert!(allocations > 0, "at least one allocation should succeed");
    assert!(
        heap.gc_stats().gc_cycles > 0,
        "the cap must force a collection"
    );
}

#[test]
fn young_trailing_allocation_uses_pending_trace_before_publication() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static PENDING: AtomicUsize = AtomicUsize::new(0);
    struct Tail {
        published: bool,
    }
    impl otter_gc::SafeTraceable for Tail {
        const TYPE_TAG: u8 = 0xF8;
        fn trace_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {
            assert!(
                self.published,
                "heap tracer received an unpublished stack body"
            );
        }
        fn trace_pending_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {
            assert!(!self.published);
            PENDING.fetch_add(1, Ordering::Relaxed);
        }
    }
    let mut heap = GcHeap::with_max_heap_bytes(4096).expect("heap");
    for _ in 0..64 {
        let scope = HandleScope::new(heap.handle_stack());
        scope
            .alloc_trailing(&mut heap, Tail { published: false }, 1024)
            .expect("young trailing allocation")
            .update(
                &mut heap,
                otter_gc::gc_field!(Tail, published),
                |published| *published = true,
            );
    }
    assert!(heap.gc_stats().gc_cycles > 0);
    assert!(PENDING.load(Ordering::Relaxed) > 0);
}

#[test]
fn an_initialized_young_tail_survives_scavenges_and_full_collections() {
    let mut heap = GcHeap::new().expect("heap");
    let scope = HandleScope::new(heap.handle_stack());
    let vector = {
        let inner = otter_gc::EscapableHandleScope::new(&scope);
        let leaf = inner
            .alloc(&mut heap, OpaqueLeaf { payload: 0xC0FFEE })
            .unwrap();
        let vector = OpaqueVector::allocate_filled(&mut heap, &inner, 5, &leaf).unwrap();
        inner.escape(&vector)
    };
    for round in 0..3 {
        if round == 2 {
            heap.collect_full(&mut |_| {}).expect("full collection");
        } else {
            heap.collect_minor(EmptyRoots).expect("scavenge");
        }
    }
    let first = vector.borrow(&heap).read_resident(|body| {
        assert_eq!(body.len(), 5);
        let first = body.get(0);
        assert!((1..body.len()).all(|i| body.get(i) == first));
        first
    });
    assert_live_leaf(&heap, first, 0xC0FFEE);
}

#[test]
fn an_initialized_tail_under_bootstrap_tenuring_is_barriered_to_its_young_children() {
    let mut heap = GcHeap::new().expect("heap");
    let scope = HandleScope::new(heap.handle_stack());
    let vector = {
        let inner = otter_gc::EscapableHandleScope::new(&scope);
        let leaf = inner.alloc(&mut heap, OpaqueLeaf { payload: 7 }).unwrap();
        heap.set_tenure_all(true);
        let vector = OpaqueVector::allocate_filled(&mut heap, &inner, 3, &leaf).unwrap();
        inner.escape(&vector)
    };
    heap.set_tenure_all(false);
    // Only the old vector roots the young leaf: the scavenge finds it
    // through the card the initializer's barrier scan recorded.
    heap.collect_minor(EmptyRoots).expect("scavenge");
    let element = vector.borrow(&heap).read_resident(|body| body.get(2));
    assert_live_leaf(&heap, element, 7);
}

fn assert_live_leaf(heap: &GcHeap, element: otter_gc::Gc<()>, expected: u64) {
    let mut payload = None;
    heap.for_each_live_body(|_, body| {
        if body.raw() == element.raw() {
            payload = Some(body.downcast::<OpaqueLeaf>().unwrap().payload);
        }
    });
    assert_eq!(payload, Some(expected));
}
