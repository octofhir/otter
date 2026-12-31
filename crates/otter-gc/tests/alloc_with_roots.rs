//! Root-aware allocation contract: callers that hold live slots
//! outside the heap's handle/global tables can expose them to
//! allocation-triggered collection.

#![forbid(unsafe_code)]

use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap};

struct Block {
    _payload: [u8; 3 * 1024],
}

struct Leaf {
    _payload: [u8; 3 * 1024],
}

struct Holder {
    child: Gc<Leaf>,
    _payload: [u8; 3 * 1024],
}

impl SafeTraceable for Block {
    const TYPE_TAG: u8 = 0x35;

    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

impl SafeTraceable for Leaf {
    const TYPE_TAG: u8 = 0x36;

    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

impl SafeTraceable for Holder {
    const TYPE_TAG: u8 = 0x37;

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.child);
    }
}

#[test]
fn initializer_reads_forwarded_pending_handle_after_stress_collection() {
    let mut heap = GcHeap::new().unwrap();
    let before = heap
        .alloc(Leaf {
            _payload: [73; 3 * 1024],
        })
        .unwrap();
    let child = otter_gc::SharedHandle::new(before);
    heap.set_gc_stress(1, false);
    let holder = heap
        .alloc_trailing_with_roots_initialized(
            Holder {
                child: Gc::null(),
                _payload: [0; 3 * 1024],
            },
            0,
            &mut |trace| trace.handle_shared(&child),
            |body, _| body.child = child.get(),
        )
        .unwrap();
    assert_ne!(child.get(), before);
    let mut found = [false; 2];
    heap.for_each_live_body(|_, body| {
        if body.raw() == holder.raw() {
            assert_eq!(body.downcast::<Holder>().unwrap().child, child.get());
            found[0] = true;
        } else if body.raw() == child.get().raw() {
            assert_eq!(body.downcast::<Leaf>().unwrap()._payload[0], 73);
            found[1] = true;
        }
    });
    assert_eq!(found, [true; 2]);
}

#[test]
fn alloc_with_roots_preserves_external_stack_slot_during_emergency_gc() {
    let mut heap = GcHeap::with_max_heap_bytes(8 * 1024).expect("heap");

    let mut rooted: Gc<Block> = heap
        .alloc(Block {
            _payload: [0; 3 * 1024],
        })
        .expect("first block fits");
    let _unrooted = heap
        .alloc(Block {
            _payload: [0; 3 * 1024],
        })
        .expect("second block fits");

    let mut external_visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
        visitor.handle(&mut rooted);
    };

    let third = heap.alloc_with_roots(
        Block {
            _payload: [0; 3 * 1024],
        },
        &mut external_visit,
    );
    assert!(
        third.is_ok(),
        "third block should fit after collecting only the unrooted block"
    );
    assert!(
        !rooted.is_null(),
        "external root slot must remain populated"
    );
    assert!(
        heap.tracked_bytes() > 5 * 1024,
        "rooted first block and third block should both remain accounted"
    );
}

#[test]
fn alloc_with_roots_traces_pending_payload_during_emergency_gc() {
    let mut heap = GcHeap::with_max_heap_bytes(8 * 1024).expect("heap");

    let leaf = heap
        .alloc(Leaf {
            _payload: [0; 3 * 1024],
        })
        .expect("leaf fits");
    let _unrooted = heap
        .alloc(Block {
            _payload: [0; 3 * 1024],
        })
        .expect("block fits");

    let holder = heap.alloc_with_roots(
        Holder {
            child: leaf,
            _payload: [0; 3 * 1024],
        },
        &mut |_| {},
    );
    assert!(
        holder.is_ok(),
        "holder should fit after collecting only the unrelated block"
    );
    assert!(
        heap.tracked_bytes() > 5 * 1024,
        "pending holder payload should keep its child live through emergency GC"
    );
}

#[test]
fn reserve_bytes_with_roots_preserves_external_stack_slot_during_emergency_gc() {
    let mut heap = GcHeap::with_max_heap_bytes(8 * 1024).expect("heap");

    let mut rooted: Gc<Leaf> = heap
        .alloc(Leaf {
            _payload: [0; 3 * 1024],
        })
        .expect("leaf fits");
    let _unrooted = heap
        .alloc(Block {
            _payload: [0; 3 * 1024],
        })
        .expect("block fits");

    let mut external_visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
        visitor.handle(&mut rooted);
    };
    heap.reserve_bytes_with_roots(3 * 1024, &mut external_visit)
        .expect("reservation should fit after collecting only the unrooted block");

    assert!(
        !rooted.is_null(),
        "external root slot must remain populated"
    );
    assert!(
        heap.tracked_bytes() > 5 * 1024,
        "rooted leaf and reservation should both remain accounted"
    );
}

#[test]
fn try_alloc_no_collect_allocates_in_young_space_without_roots() {
    let mut heap = GcHeap::new().expect("heap");

    let block = heap.try_alloc_no_collect(Block {
        _payload: [0; 3 * 1024],
    });

    assert!(
        block.is_some(),
        "nursery room should satisfy no-collect alloc"
    );
    let stats = heap.stats();
    assert!(
        stats.new_allocated_bytes > 0,
        "no-collect allocation should land in young space"
    );
    assert_eq!(
        stats.old_allocated_bytes, 0,
        "no-collect allocation must not overflow to old space"
    );
}

#[test]
fn try_alloc_no_collect_misses_without_booking_cap_on_overshoot() {
    let mut heap = GcHeap::with_max_heap_bytes(1024).expect("heap");

    let before = heap.tracked_bytes();
    let block = heap.try_alloc_no_collect(Block {
        _payload: [0; 3 * 1024],
    });

    assert!(block.is_none(), "cap overshoot should use rooted slow path");
    assert_eq!(
        heap.tracked_bytes(),
        before,
        "miss must not leave cap accounting booked"
    );
}

#[test]
fn try_alloc_no_collect_misses_when_nursery_needs_collection() {
    let mut heap = GcHeap::new().expect("heap");
    while heap
        .try_alloc_no_collect(Block {
            _payload: [0; 3 * 1024],
        })
        .is_some()
    {}

    let stats = heap.stats();
    assert!(
        stats.old_allocated_bytes == 0,
        "no-collect allocation must not fall back to old space"
    );
    assert!(
        stats.last_scavenge.copied_bytes == 0
            && stats.last_scavenge.promoted_bytes == 0
            && stats.last_scavenge.slot_updates == 0,
        "no-collect allocation must not run a scavenge"
    );
}

#[test]
fn reserve_bytes_with_roots_rejects_impossible_request_without_gc() {
    let mut heap = GcHeap::with_max_heap_bytes(8 * 1024).expect("heap");
    let mut visited = false;
    let mut external_visit = |_visitor: &mut otter_gc::BodyTracer<'_>| {
        visited = true;
    };

    let err = heap
        .reserve_bytes_with_roots(16 * 1024, &mut external_visit)
        .expect_err("single reservation larger than cap cannot fit");

    assert!(
        !visited,
        "impossible reservation should fail before emergency GC"
    );
    assert!(matches!(
        err,
        otter_gc::OutOfMemory::HeapCapExceeded {
            requested_bytes: 16384,
            heap_limit_bytes: 8192,
        }
    ));
}
