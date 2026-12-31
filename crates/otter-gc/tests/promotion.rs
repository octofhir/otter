//! Promotion: an object surviving one scavenge moves to old gen
//! on the next.

#![forbid(unsafe_code)]

use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{GcHeap, HandleScope};

struct Tag(#[allow(dead_code)] u64);
impl SafeTraceable for Tag {
    const TYPE_TAG: u8 = 0x50;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

#[test]
fn objects_promote_after_one_survival() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Tag>();
    let scope = HandleScope::new(heap.handle_stack());
    let mut roots = Vec::new();
    for _ in 0..10 {
        let root = scope.alloc(&mut heap, Tag(0)).unwrap();
        assert!(root.borrow(&heap).is_young());
        roots.push(root);
    }

    // First scavenge — copies them to to-space and sets that page's age
    // mark above them; the second scavenge finds them below the mark and
    // promotes.
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
    // Second scavenge — survivors should land in old space.
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");

    for root in &roots {
        assert!(!root.borrow(&heap).is_young(), "object did not promote");
    }
}

#[test]
fn fresh_objects_on_a_survivor_page_are_copied_before_promotion() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Tag>();
    let scope = HandleScope::new(heap.handle_stack());
    let survivor = scope.alloc(&mut heap, Tag(0)).unwrap();
    // The survivor is copied to to-space; after the flip its page is the
    // mutator's from-space page again.
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
    assert!(survivor.borrow(&heap).is_young());

    // Allocated after the collection, on the survivor's page, above its mark.
    let fresh = scope.alloc(&mut heap, Tag(0)).unwrap();
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
    assert!(
        !survivor.borrow(&heap).is_young(),
        "a second survival promotes"
    );
    assert!(
        fresh.borrow(&heap).is_young(),
        "a first survival copies within the nursery even on an aged page"
    );

    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
    assert!(!fresh.borrow(&heap).is_young());
}
