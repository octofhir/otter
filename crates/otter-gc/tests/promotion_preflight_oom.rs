//! Promotion reservation must fail before a copying collection mutates roots.
//!
//! # Contents
//! - A saturated cage with a full old-space tail exercises atomic preflight failure.
//!
//! # Invariants
//! - cage exhaustion leaves root offsets and forwarding headers unchanged;
//! - a partially acquired reservation is returned to the cage;
//! - old space receives no partial reservation pages.
//!
//! # See also
//! - `space::OldSpace::reserve_promotion_pages` for the existing-tail capacity proof.

#![forbid(unsafe_code)]

use otter_gc::page::{CELL_SIZE, PAGE_PAYLOAD_SIZE};
use otter_gc::{
    BodyTracer, EmptyRoots, Gc, GcHeap, HandleScope, OutOfMemory, PAGE_SIZE, SafeTraceable,
    cage_stats, init_cage_with_size,
};

struct Cell(Gc<Cell>);

impl SafeTraceable for Cell {
    const TYPE_TAG: u8 = 0xE5;

    fn trace_slots_safe(&mut self, tracer: &mut BodyTracer<'_>) {
        tracer.handle(&mut self.0);
    }
}

#[test]
fn promotion_preflight_oom_leaves_heap_unmodified() {
    // Page zero, two semispaces and one old page exhaust this cage.
    init_cage_with_size(PAGE_SIZE * 4).expect("small cage");
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    heap.register_traceable::<Cell>();
    let scope = HandleScope::new(heap.handle_stack());
    let young = scope.alloc(&mut heap, Cell(Gc::null())).unwrap();
    let bytes = (PAGE_PAYLOAD_SIZE / 4 / CELL_SIZE) * CELL_SIZE;
    let mut parent = None;
    for _ in 0..4 {
        let old = scope
            .alloc_old_trailing(
                &mut heap,
                Cell(Gc::null()),
                bytes - otter_gc::header::HEADER_SIZE - size_of::<Cell>(),
            )
            .unwrap();
        parent = Some(old);
    }
    let parent = parent.unwrap();
    parent.store_field(&mut heap, &young, otter_gc::gc_field!(Cell, 0));
    let before = young.borrow(&heap).offset();
    let free_before = cage_stats().unwrap().free_pages;
    assert_eq!(free_before, 0);
    assert_eq!(
        heap.collect_minor(EmptyRoots),
        Err(OutOfMemory::CageExhausted)
    );
    assert_eq!(young.borrow(&heap).offset(), before);
    assert!(young.borrow(&heap).is_young());
    assert!(parent.borrow(&heap).is_remembered());
    assert_eq!(cage_stats().unwrap().free_pages, free_before);
}
