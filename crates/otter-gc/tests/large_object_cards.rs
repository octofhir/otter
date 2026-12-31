//! Ownership of large bodies across initialization, promotion and release.
//!
//! # Contents
//! - Rollback of a failed initializer in either large-object space.
//! - In-place promotion, remembered edges and capacity scavenges.
//!
//! # Invariants
//! Only a published body participates in tracing. An aborted reservation
//! releases its current payload exactly once, even when the initializer
//! replaced an owned field. A surviving large body keeps its address.
//!
//! # See also
//! [GcHeap::alloc_trailing_at_site_with_roots_initialized] selects the generation.

#![forbid(unsafe_code)]

use std::sync::Arc;

use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, HandleScope, SitePlacement};

struct Small {
    child: Gc<Small>,
}

impl SafeTraceable for Small {
    const TYPE_TAG: u8 = 0x62;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.child);
    }
}

/// Body whose trailing ballast is fat enough to land in large-object
/// space (> LARGE_OBJECT_THRESHOLD = half a page). The ballast trails the
/// body so the allocator never moves it by value. `owner` tells whether
/// the body's drop glue ran.
struct Big {
    child: Gc<Small>,
    owner: Arc<()>,
}

const BALLAST_BYTES: usize = 192 * 1024;

impl SafeTraceable for Big {
    const TYPE_TAG: u8 = 0x63;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.child);
    }
}

fn heap() -> GcHeap {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Small>();
    heap.register_traceable::<Big>();
    heap
}

#[test]
fn aborted_large_initialization_releases_the_current_payload_once() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    for (placement, reason) in [
        (SitePlacement::Young(0), "abort large body"),
        (SitePlacement::Old, "abort large body"),
        // Birth bookkeeping can still fail after the initializer returns.
        (SitePlacement::Young(1), "unregistered allocation site"),
    ] {
        let mut heap = heap();
        heap.set_gc_stress(0, false);
        let original = Arc::new(());
        let replacement = Arc::new(());
        let failure = catch_unwind(AssertUnwindSafe(|| {
            heap.alloc_trailing_at_site_with_roots_initialized(
                Big {
                    child: Gc::null(),
                    owner: Arc::clone(&original),
                },
                BALLAST_BYTES,
                placement,
                &mut |_| {},
                |body, _| {
                    body.owner = Arc::clone(&replacement);
                    assert_eq!(Arc::strong_count(&original), 1);
                    if reason == "abort large body" {
                        panic!("abort large body");
                    }
                },
            )
            .unwrap();
        }))
        .expect_err("initializer must run");
        assert_eq!(failure.downcast_ref::<&str>(), Some(&reason));
        assert_eq!(Arc::strong_count(&replacement), 1);

        // The reservation already claimed a dedicated page. Its filler
        // must stay walkable without tracing or disposing the dropped body.
        let census = heap.census();
        assert_eq!(
            census.young_large.object_count + census.large.object_count,
            0
        );
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        heap.collect_full(&mut |_| {}).unwrap();
        drop(heap);
        assert_eq!(Arc::strong_count(&original), 1);
        assert_eq!(Arc::strong_count(&replacement), 1);
    }
}

#[test]
fn unreachable_young_large_body_is_released_with_its_drop_glue() {
    let mut heap = heap();
    let owner = Arc::new(());
    let big = heap
        .alloc_trailing_with_roots(
            Big {
                child: Gc::null(),
                owner: Arc::clone(&owner),
            },
            BALLAST_BYTES,
            &mut |_| {},
        )
        .expect("large alloc");
    assert!(heap.is_young(big));
    assert_eq!(heap.census().young_large.object_count, 1);
    assert_eq!(Arc::strong_count(&owner), 2);

    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");

    let census = heap.census();
    assert_eq!(census.young_large.object_count, 0);
    assert_eq!(census.large.object_count, 0);
    assert_eq!(
        Arc::strong_count(&owner),
        1,
        "the released body was dropped"
    );
}

#[test]
fn reachable_young_large_body_is_promoted_in_place_and_keeps_its_edges() {
    let mut heap = heap();
    let scope = HandleScope::new(heap.handle_stack());
    let root = scope
        .alloc_trailing(
            &mut heap,
            Big {
                child: Gc::null(),
                owner: Arc::new(()),
            },
            BALLAST_BYTES,
        )
        .expect("large alloc");
    let big = root.borrow(&heap).offset();
    for promoted in [false, true] {
        // A temporary child root must disappear before each scavenge.
        // Only the parent's field keeps the child alive.
        let before = {
            let inner = HandleScope::new(heap.handle_stack());
            let child = inner
                .alloc(&mut heap, Small { child: Gc::null() })
                .expect("child");
            root.store_field(&mut heap, &child, otter_gc::gc_field!(Big, child));
            if promoted {
                assert!(root.borrow(&heap).is_remembered());
            }
            child.borrow(&heap).offset()
        };
        heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
        assert_eq!(
            root.borrow(&heap).offset(),
            big,
            "a large body is never copied"
        );
        assert!(!root.borrow(&heap).is_young(), "promoted in place");
        let moved = root.read(&heap, |body| body.child);
        assert!(!moved.is_null(), "edge lost after scavenge");
        assert_ne!(moved.offset(), before, "child did not move");
        assert_eq!(heap.debug_header_tag(moved), Some(Small::TYPE_TAG));
        let census = heap.census();
        assert_eq!(census.young_large.object_count, 0);
        assert_eq!(census.large.object_count, 1);
    }
}

#[test]
fn young_large_bodies_past_the_nursery_capacity_scavenge_first() {
    let mut heap = heap();
    let before = heap.gc_stats().minor_gc_cycles;
    // Unrooted bodies: each scavenge the capacity forces releases them all.
    for _ in 0..512 {
        heap.alloc_trailing_with_roots(
            Big {
                child: Gc::null(),
                owner: Arc::new(()),
            },
            BALLAST_BYTES,
            &mut |_| {},
        )
        .expect("large alloc");
    }
    assert!(heap.gc_stats().minor_gc_cycles > before);
    assert!(heap.census().young_large.page_count < 512);
}
