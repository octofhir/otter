//! Root relocation, page handoff and promotion in the nursery.
//!
//! # Contents
//! - Local and external slot forwarding, shared children and dead payloads.
//!
//! # Invariants
//! - Every post-collection read uses a relocated handle.
//! - A child shared by multiple parents is evacuated exactly once.

#![forbid(unsafe_code)]

use otter_gc::{BodyTracer, Gc, GcHeap, HandleScope, SafeTraceable};
use std::sync::atomic::{AtomicUsize, Ordering};

static YOUNG_DROP_COUNT: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
struct Cell {
    payload: u32,
}

impl SafeTraceable for Cell {
    const TYPE_TAG: u8 = 0x40;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

struct DropCell(#[allow(dead_code)] u64);

impl SafeTraceable for DropCell {
    const TYPE_TAG: u8 = 0x41;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

impl Drop for DropCell {
    fn drop(&mut self) {
        YOUNG_DROP_COUNT.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn scavenge_keeps_rooted_objects_alive() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Cell>();

    let scope = HandleScope::new(heap.handle_stack());
    let mut roots = Vec::new();
    let mut originals = Vec::new();
    for i in 0..100u32 {
        let g = heap.alloc(Cell { payload: i }).expect("alloc");
        if i % 2 == 0 {
            originals.push(g.offset());
            roots.push(scope.local(g));
        }
    }
    // Trigger scavenge.
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");

    // Each rooted local still resolves to a valid header whose
    // payload matches the original.
    for (idx, l) in roots.iter().enumerate() {
        let g = l.get();
        assert!(!g.is_null(), "local {idx} went to null after scavenge");
        assert_ne!(g.offset(), originals[idx]);
        let v = heap.read_payload(g, |cell| cell.payload);
        assert_eq!(v, (idx as u32) * 2, "payload mismatch after scavenge");
    }
}

#[test]
fn scavenge_with_external_root_survives() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Cell>();
    let g = heap.alloc(Cell { payload: 42 }).unwrap();
    let before = g.raw();
    let mut slot = g;
    // Run scavenge feeding `slot` as an external root.
    heap.collect_minor_with_roots(&mut |v| v.handle(&mut slot))
        .expect("minor GC");
    assert_ne!(slot.raw(), before);
    let new_g = heap
        .cast_raw_if_type::<Cell>(slot.raw())
        .expect("relocated cell");
    assert_eq!(heap.read_payload(new_g, |cell| cell.payload), 42);
}

#[test]
fn scavenge_drops_unreachable_young_bodies() {
    YOUNG_DROP_COUNT.store(0, Ordering::SeqCst);
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<DropCell>();

    let _dead = heap.alloc(DropCell(0)).expect("alloc young body");
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");

    assert_eq!(YOUNG_DROP_COUNT.load(Ordering::SeqCst), 1);
}

struct Parent {
    child: Gc<Leaf>,
}

struct Leaf([u32; 48]);

impl SafeTraceable for Parent {
    const TYPE_TAG: u8 = 0x42;
    fn trace_slots_safe(&mut self, tracer: &mut BodyTracer<'_>) {
        tracer.handle(&mut self.child);
    }
}

impl SafeTraceable for Leaf {
    const TYPE_TAG: u8 = 0x43;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

#[test]
fn shared_children_survive_multi_page_evacuation_and_promotion() {
    let mut heap = GcHeap::new().unwrap();
    // Build one batch above the parallel threshold before the first pause.
    heap.set_gc_stress(0, false);
    heap.register_traceable::<Parent>();
    heap.register_traceable::<Leaf>();
    let scope = HandleScope::new(heap.handle_stack());
    let mut roots = Vec::new();
    for i in 0..8192 {
        let child = heap.alloc(Leaf([i; 48])).unwrap();
        let first = scope.local(heap.alloc(Parent { child }).unwrap());
        let second = scope.local(heap.alloc(Parent { child }).unwrap());
        roots.push((first, second));
    }
    assert_eq!(heap.gc_cycle_counts().0, 0);
    for _ in 0..2 {
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        for (i, (first, second)) in roots.iter().enumerate() {
            let a = heap.read_payload(first.get(), |parent| parent.child);
            let b = heap.read_payload(second.get(), |parent| parent.child);
            assert_eq!(a.offset(), b.offset());
            heap.read_payload(a, |leaf| assert_eq!(leaf.0, [i as u32; 48]));
        }
    }
}
