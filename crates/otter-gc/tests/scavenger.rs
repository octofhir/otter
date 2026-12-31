//! Root relocation, page handoff and promotion in the nursery.
//!
//! # Contents
//! - Local and external slot forwarding, shared children and dead payloads.
//!
//! # Invariants
//! - Every post-collection read uses a relocated handle.
//! - A child shared by multiple parents is evacuated exactly once.
//! - Copying and promotion transfer the sole obligation to drop a payload.
//!
//! # See also
//! [otter_gc::GcHeap::collect_minor] drives nursery evacuation.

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

struct DropCell(u64);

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
        let cell = Cell { payload: i };
        if i % 2 == 0 {
            let root = scope.alloc(&mut heap, cell).expect("alloc");
            originals.push(root.borrow(&heap).offset());
            roots.push(root);
        } else {
            heap.alloc(cell).expect("unrooted allocation");
        }
    }
    // Trigger scavenge.
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");

    // Each rooted local still resolves to a valid header whose
    // payload matches the original.
    for (idx, l) in roots.iter().enumerate() {
        let g = l.borrow(&heap);
        assert_ne!(g.offset(), 0, "local {idx} went to null after scavenge");
        assert_ne!(g.offset(), originals[idx]);
        let v = g.read(|cell| cell.payload);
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
    let mut payload = None;
    heap.for_each_live_body(|_, body| {
        if body.raw() == slot.raw() {
            payload = Some(body.downcast::<Cell>().unwrap().payload);
        }
    });
    assert_eq!(payload, Some(42));
}

#[test]
fn scavenge_drops_unreachable_young_bodies_and_transfers_live_ownership() {
    YOUNG_DROP_COUNT.store(0, Ordering::SeqCst);
    let mut heap = GcHeap::new().expect("heap");
    heap.set_gc_stress(0, false);
    heap.register_traceable::<DropCell>();

    let _dead = heap.alloc(DropCell(0)).expect("alloc young body");
    {
        let scope = HandleScope::new(heap.handle_stack());
        let live = scope.alloc_trailing(&mut heap, DropCell(17), 13).unwrap();
        // An odd tail exercises alignment padding in both destinations.
        for young in [true, false] {
            let before = live.borrow(&heap).offset();
            heap.collect_minor(otter_gc::EmptyRoots).unwrap();
            let current = live.borrow(&heap);
            assert_ne!(current.offset(), before);
            assert_eq!(current.is_young(), young);
            assert_eq!(current.read(|body| body.0), 17);
            assert_eq!(YOUNG_DROP_COUNT.load(Ordering::SeqCst), 1);
        }
    }

    heap.collect_full(&mut |_| {}).unwrap();
    drop(heap);
    assert_eq!(YOUNG_DROP_COUNT.load(Ordering::SeqCst), 2);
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
        let first = scope
            .alloc(&mut heap, Parent { child: Gc::null() })
            .unwrap();
        let second = scope
            .alloc(&mut heap, Parent { child: Gc::null() })
            .unwrap();
        let inner = HandleScope::new(heap.handle_stack());
        let child = inner.alloc(&mut heap, Leaf([i; 48])).unwrap();
        first.store_field(&mut heap, &child, otter_gc::gc_field!(Parent, child));
        second.store_field(&mut heap, &child, otter_gc::gc_field!(Parent, child));
        roots.push((first, second));
    }
    assert_eq!(heap.gc_cycle_counts().0, 0);
    for _ in 0..2 {
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        // A single independent walk detects duplicate evacuations even
        // if both parents happened to point to the same surviving copy.
        let mut offsets = vec![None; roots.len()];
        heap.for_each_live_body(|_, body| {
            if let Some(leaf) = body.downcast::<Leaf>() {
                let id = leaf.0[0];
                assert_eq!(leaf.0, [id; 48]);
                assert!(offsets[id as usize].replace(body.raw()).is_none());
            }
        });
        for ((first, second), expected) in roots.iter().zip(offsets) {
            let expected = expected.expect("missing shared leaf");
            for parent in [first, second] {
                assert_eq!(parent.read(&heap, |p| p.child.raw()), expected);
            }
        }
    }
}
