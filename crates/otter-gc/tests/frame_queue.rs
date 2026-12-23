//! Independent ownership of queued roots during a mutator turn.
//!
//! # Contents
//! - Promotion and marking after the original queue handle goes away.
//! - Dropping the last publication releases the payload at the next sweep.
//!
//! # Invariants
//! - The queued handle is the sole strong edge throughout both collections.
//! - All observable state outside the queue contains counters only.
//!
//! # See also
//! - [otter_gc::FrameRoots].

#![forbid(unsafe_code)]

use otter_gc::{
    BodyTracer, EmptyRoots, FrameInputs, FrameRoots, Gc, GcEdge, GcHeap, RootRelocator,
    SafeTraceable,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct Payload(Arc<AtomicUsize>);

impl SafeTraceable for Payload {
    const TYPE_TAG: u8 = 0xde;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

impl Drop for Payload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Queue {
    only: Gc<Payload>,
}

impl FrameInputs for Queue {
    fn mark(&self, visit: &mut dyn FnMut(GcEdge)) {
        if let Some(edge) = GcEdge::from_gc(self.only) {
            visit(edge);
        }
    }

    fn relocate(&mut self, pass: &mut RootRelocator<'_>) {
        self.only.relocate_root(pass);
    }
}

#[test]
fn publication_outlives_staging_handle_and_ends_with_turn() {
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let drops = Arc::new(AtomicUsize::new(0));
    let mut queue = FrameRoots::<Queue>::default();
    let value = heap.alloc(Payload(drops.clone())).unwrap();
    queue.update(|inputs| inputs.only = value);
    GcHeap::with_frame_roots(
        &mut heap,
        queue.publication(),
        |heap| heap,
        |heap| {
            drop(queue);
            for _ in 0..2 {
                heap.collect_minor(EmptyRoots).unwrap();
            }
            heap.collect_full(&mut |_| {}).unwrap();
            assert_eq!(drops.load(Ordering::Relaxed), 0);
        },
    );
    heap.collect_full(&mut |_| {}).unwrap();
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}
