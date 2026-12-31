//! A throughput collection's sweep behind its pause.
//!
//! # Contents
//! - Dead cells' drops run, kept cells survive and cells allocated while the
//!   helpers sweep stay live through the cycle's end and the next collection.
//!
//! # Invariants
//! - Every retained cell is reachable from one of the heap's typed chains.

#![forbid(unsafe_code)]

use std::sync::Arc;

use crate::Gc;
use crate::observation::GcPauseTrigger;
use crate::trace::{BodyTracer, SafeTraceable};
use crate::{FullGcGoal, GcHeap};

struct Cell {
    next: Gc<Cell>,
    marker: u64,
    _witness: Option<Arc<()>>,
}

impl SafeTraceable for Cell {
    const TYPE_TAG: u8 = 0xed;

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.next);
    }
}

#[derive(Default)]
struct Chains([Gc<Cell>; 2]);

impl crate::RootStorage for Chains {
    fn mark(&self, visit: &mut dyn FnMut(crate::GcEdge)) {
        for head in &self.0 {
            head.mark(visit);
        }
    }
    fn relocate(&mut self, pass: &mut crate::RootRelocator<'_>) {
        for head in &mut self.0 {
            head.relocate_root(pass);
        }
    }
}

fn push(heap: &mut GcHeap, root: usize, marker: u64) {
    let next = heap.isolate_roots_mut::<Chains>().0[root];
    let cell = heap
        .alloc_old(Cell {
            next,
            marker,
            _witness: None,
        })
        .expect("old cell");
    heap.isolate_roots_mut::<Chains>().0[root] = cell;
}

/// The markers of the chain at `root`, newest first.
fn chain(heap: &GcHeap, root: usize) -> Vec<u64> {
    let mut markers = Vec::new();
    let mut cell = heap.isolate_roots::<Chains>().unwrap().0[root];
    while !cell.is_null() {
        cell = heap.borrow_current(cell).read(|body| {
            markers.push(body.marker);
            body.next
        });
    }
    markers
}

#[test]
fn a_sweep_behind_its_pause_keeps_kept_and_new_cells_and_drops_the_dead() {
    let mut heap = GcHeap::new().expect("heap");
    heap.set_gc_stress(0, false);
    let witness = Arc::new(());
    const KEPT: u64 = 40_000;
    for marker in 0..KEPT {
        push(&mut heap, 0, marker);
        heap.alloc_old(Cell {
            next: Gc::null(),
            marker,
            _witness: Some(Arc::clone(&witness)),
        })
        .expect("dead cell");
    }
    assert_eq!(Arc::strong_count(&witness), KEPT as usize + 1);
    heap.collect_full_observed(
        &mut |_| {},
        GcPauseTrigger::Explicit,
        FullGcGoal::Throughput,
    )
    .expect("full collection");
    let behind = heap.is_sweeping();
    assert!(
        behind || std::thread::available_parallelism().map_or(1, |n| n.get()) == 1,
        "a throughput collection over many pages sweeps behind its pause"
    );
    // Old allocation while the helpers sweep reaches only fresh pages or
    // pages whose walk was applied.
    const FRESH: u64 = 10_000;
    for marker in 0..FRESH {
        push(&mut heap, 1, KEPT + marker);
    }
    heap.finish_sweeping();
    assert!(!heap.is_sweeping());
    assert_eq!(
        Arc::strong_count(&witness),
        1,
        "every dead cell dropped once"
    );
    let expected_kept: Vec<u64> = (0..KEPT).rev().collect();
    let expected_fresh: Vec<u64> = (KEPT..KEPT + FRESH).rev().collect();
    assert_eq!(chain(&heap, 0), expected_kept);
    assert_eq!(chain(&heap, 1), expected_fresh);
    // The next collection finds both chains whole.
    heap.collect_full(&mut |_| {}).expect("second collection");
    assert_eq!(chain(&heap, 0), expected_kept);
    assert_eq!(chain(&heap, 1), expected_fresh);
    assert!(heap.gc_stats().gc_cycles >= 2);
}

#[test]
fn whole_dead_pages_reclaim_plain_and_owned_payloads_exactly_once() {
    use crate::test_support::OpaqueLeaf;

    let mut heap = GcHeap::new().expect("heap");
    heap.set_gc_stress(0, false);
    let witness = Arc::new(());
    for marker in 0..12_000 {
        heap.alloc_old(OpaqueLeaf { payload: marker }).unwrap();
        heap.alloc_old(Cell {
            next: Gc::null(),
            marker,
            _witness: Some(Arc::clone(&witness)),
        })
        .unwrap();
    }
    let before = heap.census().old;
    assert!(before.page_count > 1);
    assert_eq!(before.object_count, 24_000);
    assert_eq!(Arc::strong_count(&witness), 12_001);

    heap.collect_full(&mut |_| {}).unwrap();
    assert_eq!(
        heap.gc_stats().last_gc_reclaimed_bytes as u64,
        before.live_bytes
    );
    assert_eq!(heap.census().old.object_count, 0);
    assert_eq!(Arc::strong_count(&witness), 1);

    heap.collect_full(&mut |_| {}).unwrap();
    assert_eq!(heap.gc_stats().last_gc_reclaimed_bytes, 0);
    assert_eq!(Arc::strong_count(&witness), 1);
}
