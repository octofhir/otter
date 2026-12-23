//! Trace table: register two type tags, allocate one of each,
//! verify a full GC traces correctly via the registered fns.

#![forbid(unsafe_code)]

use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, HandleScope};

struct Leaf(u64);
impl SafeTraceable for Leaf {
    const TYPE_TAG: u8 = 0x90;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

struct Node {
    next: Gc<Leaf>,
}
impl SafeTraceable for Node {
    const TYPE_TAG: u8 = 0x91;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.next);
    }
}

#[test]
fn full_gc_walks_through_registered_trace_fns() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Leaf>();
    heap.register_traceable::<Node>();

    let scope = HandleScope::new(heap.handle_stack());
    let leaf = heap.alloc(Leaf(0xCAFE)).unwrap();
    let node = heap.alloc(Node { next: leaf }).unwrap();
    let root = scope.local(node);
    // Promote both to old gen so the full mark phase walks
    // them.
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
    heap.collect_full(&mut |_| {}).expect("full GC");
    // Both still reachable: leaf via node.next, node via root.
    let child = heap.read_payload(root.get(), |node| node.next);
    assert_eq!(heap.raw_type_tag(child.raw()), Some(Leaf::TYPE_TAG));
    assert_eq!(heap.read_payload(child, |leaf| leaf.0), 0xCAFE);
}

#[test]
fn raw_cast_rejects_an_unregistered_type_with_the_same_tag() {
    struct OtherLeaf {
        _words: [u64; 4],
    }
    impl SafeTraceable for OtherLeaf {
        const TYPE_TAG: u8 = Leaf::TYPE_TAG;
        fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
    }

    let mut heap = GcHeap::new().unwrap();
    let leaf = heap.alloc(Leaf(7)).unwrap();
    assert!(heap.trace_table().registered_as::<Leaf>());
    assert!(!heap.trace_table().registered_as::<OtherLeaf>());
    assert!(heap.cast_raw_if_type::<OtherLeaf>(leaf.raw()).is_none());
    assert_eq!(
        heap.cast_raw_if_type::<Leaf>(leaf.raw()).unwrap().offset(),
        leaf.offset()
    );
}

#[test]
fn erased_handles_require_an_active_region_in_the_registering_heap() {
    struct Collision {
        _words: [u64; 4],
    }
    impl SafeTraceable for Collision {
        const TYPE_TAG: u8 = Leaf::TYPE_TAG;
        fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
    }

    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let mut other = GcHeap::new().unwrap();
    other.register_traceable::<Collision>();
    let scope = HandleScope::new(heap.handle_stack());
    let young = scope.local(heap.alloc(Leaf(1)).unwrap());
    let old = scope.local(heap.alloc_old(Leaf(2)).unwrap());
    let large = scope.local(
        heap.alloc_trailing_with_roots(Leaf(3), 200 * 1024, &mut |_| {})
            .unwrap(),
    );
    for _ in 0..2 {
        for raw in [young.get().raw(), old.get().raw(), large.get().raw()] {
            assert!(heap.cast_raw_if_type::<Leaf>(raw).is_some());
            assert!(other.cast_raw_if_type::<Collision>(raw).is_none());
        }
        let previous = young.get().raw();
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        assert_ne!(young.get().offset(), previous.offset());
        assert!(heap.raw_type_tag(previous).is_none());
    }
    let released = large.get().raw();
    assert!(heap.cast_raw_if_type::<Leaf>(released).is_some());
    drop(scope);
    heap.collect_full(&mut |_| {}).unwrap();
    assert!(heap.raw_type_tag(released).is_none());
}
