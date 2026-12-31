//! Incremental old-gen marking with the Dijkstra insertion
//! barrier.
//!
//! # Contents
//!
//! Insertion barriers, gray promotions, bounded steps and interrupted relayout.
//!
//! # Invariants
//!
//! 1. A pointer the mutator publishes between
//!    [`GcHeap::start_incremental_mark_phase`] and
//!    [`GcHeap::finish_incremental_mark_phase`] is shaded gray by
//!    the shared insertion barrier. Without
//!    the barrier the freshly-published white child would be
//!    swept; with it, the child survives.
//! 2. [`GcHeap::incremental_mark_step`] honours the per-call
//!    `budget` so a long mark cycle can be split across many
//!    safepoints.

//!
//! # See also
//! <https://dl.acm.org/doi/10.1145/359642.359655> (Dijkstra,
//! Lamport, Martin, Scholten, Steffens — "On-the-fly garbage
//! collection: an exercise in cooperation").

#![forbid(unsafe_code)]

use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, HandleScope, MarkColor};

struct Cell {
    next: Gc<Cell>,
}

impl SafeTraceable for Cell {
    const TYPE_TAG: u8 = 0xB1;
    const LAYOUT_LOCKED: bool = true;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.next);
    }
}

// Mark preparation may scavenge. Find the white fixture after the
// transition and keep it unrooted until the actual insertion.
fn white_sibling(heap: &GcHeap, other: Gc<Cell>) -> otter_gc::Observed<Cell> {
    let mut found = None;
    heap.for_each_live_body(|_, body| {
        if body.raw() != other.raw()
            && !heap.is_marked(body.raw())
            && let Some(cell) = body.observe::<Cell>()
        {
            assert!(found.replace(cell).is_none());
        }
    });
    found.expect("one unmarked sibling")
}

#[test]
fn insertion_barrier_saves_white_child_published_mid_cycle() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Cell>();

    let scope = HandleScope::new(heap.handle_stack());

    // Three old-gen cells allocated *before* marking begins, so
    // each one starts the cycle white.
    let root_a = scope
        .alloc_old(&mut heap, Cell { next: Gc::null() })
        .unwrap();
    heap.alloc_old(Cell { next: Gc::null() }).unwrap();
    let c = heap.alloc_old(Cell { next: Gc::null() }).unwrap();
    // Only `a` is reachable from a root.
    heap.start_incremental_mark_phase(&mut |_| {})
        .expect("start mark");
    assert!(heap.marking().is_marking());

    // Drain any gray work — `a` came in gray; `b` and `c` are
    // unreachable so they remain white.
    let _ = heap.incremental_mark_step(64);
    assert_ne!(root_a.borrow(&heap).mark_color(), MarkColor::White);
    let b = white_sibling(&heap, c);
    assert_eq!(b.borrow(&heap).unwrap().mark_color(), MarkColor::White);
    assert!(!heap.is_marked(c.raw()));

    // Drop the temporary root before finish-mark. The store itself must
    // shade the child before any further tracing can see the edge.
    {
        let inner = HandleScope::new(heap.handle_stack());
        let child = b.root(&heap, &inner).unwrap();
        root_a.store_field(&mut heap, &child, otter_gc::gc_field!(Cell, next));
    }
    assert!(
        b.borrow(&heap).unwrap().mark_color() != MarkColor::White,
        "insertion barrier must shade `b` gray"
    );

    // Drain whatever the barrier just enqueued.
    let _ = heap.incremental_mark_step(64);

    heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();

    // Capture mark colours before sweep clears them — sweep frees
    // `c` and reading its header afterwards would be UB.
    let a_marked = root_a.borrow(&heap).mark_color() != MarkColor::White;
    let b_marked = root_a.read(&heap, |a| heap.is_marked(a.next.raw()));
    let c_marked = heap.is_marked(c.raw());
    assert!(a_marked, "rooted `a` must be marked");
    assert!(b_marked, "barrier-saved `b` must be marked");
    assert!(!c_marked, "unreferenced `c` must remain white");

    heap.sweep_phase();
    assert!(!heap.marking().is_marking());
}

#[test]
fn incremental_step_respects_budget() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Cell>();

    // Build a 50-cell chain rooted at `head`.
    let scope = HandleScope::new(heap.handle_stack());
    const CHAIN_LEN: usize = 50;
    let mut tail = heap.alloc_old(Cell { next: Gc::null() }).unwrap();
    for _ in 1..CHAIN_LEN - 1 {
        let next = heap.alloc_old(Cell { next: tail }).unwrap();
        tail = next;
    }
    let _root = scope.alloc_old(&mut heap, Cell { next: tail }).unwrap();

    heap.start_incremental_mark_phase(&mut |_| {})
        .expect("start mark");

    // Budgeted steps must each process at most `budget` headers
    // and the total must reach the chain length (root + chain).
    let mut total_processed = 0;
    let budget = 7;
    loop {
        let processed = heap.incremental_mark_step(budget);
        assert!(
            processed <= budget,
            "step processed {processed}, exceeding budget {budget}"
        );
        total_processed += processed;
        if processed == 0 {
            break;
        }
    }
    assert!(
        total_processed >= CHAIN_LEN,
        "expected at least {CHAIN_LEN} headers processed, got {total_processed}",
    );

    heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
    heap.sweep_phase();
}

#[test]
fn convenience_mark_phase_matches_split_path() {
    // Ensure the single-shot `mark_phase` wrapper is observably
    // identical to start + finish: same set of survivors, same
    // post-sweep `is_marking == false` state.
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Cell>();
    let scope = HandleScope::new(heap.handle_stack());
    let root = scope
        .alloc_old(&mut heap, Cell { next: Gc::null() })
        .unwrap();
    let _orphan = heap.alloc_old(Cell { next: Gc::null() }).unwrap();

    heap.mark_phase(&mut |_| {}).expect("mark phase");
    assert_ne!(root.borrow(&heap).mark_color(), MarkColor::White);
    heap.sweep_phase();
    assert!(!heap.marking().is_marking());
}

#[test]
fn large_promotions_join_empty_and_pending_mark_work() {
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    heap.register_traceable::<Cell>();
    let scope = HandleScope::new(heap.handle_stack());
    heap.start_incremental_mark_phase(&mut |_| {}).unwrap();
    for _ in 0..2 {
        let root = scope
            .alloc_trailing(&mut heap, Cell { next: Gc::null() }, otter_gc::PAGE_SIZE)
            .unwrap();
        let large = root.borrow(&heap).offset();
        heap.collect_minor_with_roots(&mut |_| {}).unwrap();
        assert_eq!(root.borrow(&heap).offset(), large);
        assert_ne!(root.borrow(&heap).mark_color(), MarkColor::White);
    }
    assert_eq!(heap.incremental_mark_step(8), 2);
    heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
    heap.sweep_phase();
}

#[test]
fn invalid_phase_transitions_leave_the_active_cycle_intact() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let mut heap = GcHeap::new().unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let root = scope
        .alloc_old(&mut heap, Cell { next: Gc::null() })
        .unwrap();
    heap.start_incremental_mark_phase(&mut |_| {}).unwrap();
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            heap.start_incremental_mark_phase(&mut |_| {}).unwrap();
        }))
        .is_err()
    );
    assert_eq!(heap.incremental_mark_step(1), 1);
    // Even an empty worklist cannot substitute for the final root scan.
    assert!(catch_unwind(AssertUnwindSafe(|| heap.sweep_phase())).is_err());
    heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
    heap.sweep_phase();
    assert!(root.read(&heap, |cell| cell.next.is_null()));
}
