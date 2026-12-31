//! Typed tracing and object identity across collection.
//!
//! # Contents
//! Trace dispatch, heap-local type checks and observations after address reuse.
//!
//! # Invariants
//! An identical address and registered type cannot revive an expired observation.
//! Only a traced root keeps the original identity through collection.
//!
//! # See also
//! [otter_gc::Observed] and [otter_gc::Local].

#![forbid(unsafe_code)]

use otter_gc::raw::LocalTransfer as _;
use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, HandleScope, Local, Observed};

struct Leaf(u64);
impl SafeTraceable for Leaf {
    const TYPE_TAG: u8 = 0x90;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

struct Node {
    next: Gc<Leaf>,
    edited: bool,
}

impl Node {
    fn empty() -> Self {
        Self {
            next: Gc::null(),
            edited: false,
        }
    }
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
    let root = scope.alloc(&mut heap, Node::empty()).unwrap();
    {
        let inner = HandleScope::new(heap.handle_stack());
        let leaf = inner.alloc(&mut heap, Leaf(0xCAFE)).unwrap();
        root.store_field(&mut heap, &leaf, otter_gc::gc_field!(Node, next));
    }
    // Promote both to old gen so the full mark phase walks
    // them.
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
    heap.collect_full(&mut |_| {}).expect("full GC");
    // Both still reachable: leaf via node.next, node via root.
    let child = root.read(&heap, |node| node.next);
    assert_eq!(heap.raw_type_tag(child.raw()), Some(Leaf::TYPE_TAG));
    let mut payload = None;
    heap.for_each_live_body(|_, body| {
        if body.raw() == child.raw() {
            payload = Some(body.downcast::<Leaf>().unwrap().0);
        }
    });
    assert_eq!(payload, Some(0xCAFE));
}

#[test]
fn erased_observation_rejects_an_unregistered_type_with_the_same_tag() {
    struct OtherLeaf {
        _words: [u64; 4],
    }
    impl SafeTraceable for OtherLeaf {
        const TYPE_TAG: u8 = Leaf::TYPE_TAG;
        fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
    }

    let mut heap = GcHeap::new().unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let leaf = scope
        .alloc(&mut heap, Leaf(7))
        .unwrap()
        .observe(&heap)
        .erase();
    assert!(heap.trace_table().registered_as::<Leaf>());
    assert!(!heap.trace_table().registered_as::<OtherLeaf>());
    assert!(leaf.downcast::<OtherLeaf>(&heap).is_none());
    assert_eq!(
        leaf.downcast::<Leaf>(&heap)
            .unwrap()
            .read(&heap, |leaf| leaf.0),
        Some(7)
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
    let young = scope.alloc(&mut heap, Leaf(1)).unwrap();
    let old = scope.alloc_old(&mut heap, Leaf(2)).unwrap();
    let large = scope
        .alloc_trailing(&mut heap, Leaf(3), 200 * 1024)
        .unwrap();
    for _ in 0..2 {
        for root in [&young, &old, &large] {
            let identity = root.observe(&heap).erase();
            assert!(identity.downcast::<Leaf>(&heap).is_some());
            assert!(identity.downcast::<Collision>(&other).is_none());
        }
        assert_eq!(young.read(&heap, |leaf| leaf.0), 1);
        assert_eq!(
            heap.debug_header_tag(young.for_store(&heap)),
            Some(Leaf::TYPE_TAG)
        );
        assert_eq!(other.debug_header_tag(young.for_store(&heap)), None);
        let previous = young.for_store(&heap).raw();
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        assert_ne!(young.for_store(&heap).raw().offset(), previous.offset());
        assert!(heap.raw_type_tag(previous).is_none());
    }
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| young.for_store(&other))).is_err()
    );
    let foreign = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        young.read(&other, |_| panic!("payload exposed"));
    }));
    assert_eq!(
        foreign.unwrap_err().downcast_ref::<&str>(),
        Some(&"foreign handle scope")
    );
    let released = large.for_store(&heap).raw();
    let identity = large.observe(&heap).erase();
    assert!(identity.downcast::<Leaf>(&heap).is_some());
    drop(scope);
    heap.collect_full(&mut |_| {}).unwrap();
    assert!(heap.raw_type_tag(released).is_none());
    assert!(identity.downcast::<Leaf>(&heap).is_none());
}

#[test]
fn rooted_access_tracks_identity_when_the_nursery_reuses_an_offset() {
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let root = scope.alloc(&mut heap, Leaf(17)).unwrap();
    let initial = root.observe(&heap);
    let source = root.borrow(&heap).offset();
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    assert!(initial.borrow(&heap).is_none());
    assert_ne!(source, root.borrow(&heap).offset());

    // The only surviving cell promotes on the next pause. No new copies
    // occupy this page, so the mutator can reuse its first slot immediately.
    let saved = root.borrow(&heap).offset();
    let observed = root.observe(&heap);
    let erased = observed.erase();
    assert_eq!(observed.read(&heap, |leaf| leaf.0), Some(17));
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    assert_ne!(saved, root.borrow(&heap).offset());
    let before = heap.handle_stack().len();
    assert!(observed.root(&heap, &scope).is_none());
    assert_eq!(before, heap.handle_stack().len());
    assert!(observed.read(&heap, |_| panic!("stale read")).is_none());
    assert!(
        observed
            .update(&mut heap, otter_gc::gc_field!(Leaf, 0), |_| panic!(
                "stale write"
            ))
            .is_none()
    );
    assert!(scope.null::<Leaf>().for_store(&heap).is_null());

    let replacement = scope.alloc(&mut heap, Leaf(91)).unwrap();
    assert_eq!(replacement.borrow(&heap).offset(), saved);
    assert!(erased.downcast::<Leaf>(&heap).is_none());
    assert!(observed.erase().downcast::<Leaf>(&heap).is_none());
    assert!(
        replacement
            .observe(&heap)
            .erase()
            .downcast::<Leaf>(&heap)
            .is_some()
    );
    assert_eq!(std::mem::size_of::<Gc<Leaf>>(), 4);
    assert_eq!(
        observed.read(&heap, |_| -> u64 { panic!("read reused cell") }),
        None
    );
    assert_eq!(
        observed.update(&mut heap, otter_gc::gc_field!(Leaf, 0), |_| -> u64 {
            panic!("updated reused cell")
        }),
        None
    );
    let current = replacement.observe(&heap);
    assert_eq!(
        current.update(&mut heap, otter_gc::gc_field!(Leaf, 0), |value| {
            std::mem::replace(value, 92)
        }),
        Some(91)
    );
    assert_eq!(current.read(&heap, |leaf| leaf.0), Some(92));
    root.update(&mut heap, otter_gc::gc_field!(Leaf, 0), |value| *value += 1);
    let view = root.borrow(&heap);
    assert_eq!(std::mem::size_of_val(&view), 4);
    assert!(!view.is_young());
    assert_eq!(view.read(|leaf| leaf.0), 18);
    assert_eq!(replacement.read(&heap, |leaf| leaf.0), 92);
}

fn assert_expired_owner(
    heap: &mut GcHeap,
    scope: &HandleScope,
    stale: Observed<Node>,
    edge: &Local<'_, Leaf>,
) {
    let slots = heap.handle_stack().len();
    assert!(stale.borrow(heap).is_none());
    assert!(stale.borrow_mut(heap).is_none());
    assert!(stale.read(heap, |_| panic!("read replacement")).is_none());
    assert!(
        stale
            .update(heap, otter_gc::gc_field!(Node, edited), |_| panic!(
                "edited replacement"
            ))
            .is_none()
    );
    assert!(stale.root(heap, scope).is_none());
    assert_eq!(slots, heap.handle_stack().len());
    assert_eq!(
        stale.try_store_field(heap, edge, otter_gc::gc_field!(Node, next)),
        None
    );
}

#[test]
fn swept_owner_cannot_publish_or_mutate_its_same_type_replacement() {
    // Leave an interior hole above the small allocation buffer size.
    // Live neighbours keep this page and its allocation frontier in place.
    const TAIL: usize = 64 * 1024;
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let _before = scope.alloc_old(&mut heap, Leaf(1)).unwrap();
    let (offset, stale) = {
        let temporary = HandleScope::new(heap.handle_stack());
        let owner = temporary
            .alloc_old_trailing(&mut heap, Node::empty(), TAIL)
            .unwrap();
        (owner.borrow(&heap).offset(), owner.observe(&heap))
    };
    let pending = otter_gc::raw::Prepared::prepare(&heap, |_| Some(offset)).unwrap();
    let _after = scope.alloc_old(&mut heap, Leaf(2)).unwrap();
    heap.collect_full(&mut |_| {}).unwrap();
    let replacement = scope
        .alloc_old_trailing(&mut heap, Node::empty(), TAIL)
        .unwrap();
    assert_eq!(replacement.borrow(&heap).offset(), offset);
    assert!(
        pending
            .commit(&mut heap, |_, _| panic!("expired VM operation"))
            .is_none()
    );
    let child_offset = {
        let inner = HandleScope::new(heap.handle_stack());
        let child = inner.alloc(&mut heap, Leaf(37)).unwrap();
        assert_expired_owner(&mut heap, &inner, stale, &child);
        assert!(replacement.read(&heap, |node| node.next.is_null()));
        replacement
            .observe(&heap)
            .try_store_field(&mut heap, &child, otter_gc::gc_field!(Node, next))
            .unwrap();
        child.borrow(&heap).offset()
    };
    // The remembered edge is now the child's only reference.
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    let moved = replacement.read(&heap, |node| node.next);
    assert_ne!(moved.offset(), child_offset);
    assert_eq!(heap.raw_type_tag(moved.raw()), Some(Leaf::TYPE_TAG));
}

#[test]
fn expired_observations_cannot_read_root_or_overwrite_a_reused_cell() {
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let mut other = GcHeap::new().unwrap();
    let foreign = HandleScope::new(other.handle_stack());
    let scope = HandleScope::new(heap.handle_stack());
    let first = {
        let temporary = HandleScope::new(heap.handle_stack());
        let node = temporary.alloc(&mut heap, Node::empty()).unwrap();
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        node.borrow(&heap).offset()
    };
    let mut saved = None;
    heap.for_each_live_body(|_, body| {
        saved = body.observe::<Node>();
    });
    let saved = saved.unwrap();
    assert!(saved.borrow(&other).is_none());
    assert!(saved.read(&other, |_| panic!("foreign read")).is_none());
    assert!(
        saved
            .update(&mut other, otter_gc::gc_field!(Node, edited), |_| panic!(
                "foreign update"
            ))
            .is_none()
    );
    assert!(saved.root(&heap, &foreign).is_none());
    assert!(other.handle_stack().is_empty());
    let original = saved.root(&heap, &scope).unwrap();
    let pending = otter_gc::raw::Prepared::prepare(&heap, |_| Some(first)).unwrap();
    let local_copy = original.observe(&heap);
    assert!(local_copy.borrow(&heap).unwrap().read(|n| n.next.is_null()));
    // Promotion leaves the copied cell's page empty and ready for reuse.
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    let replacement = scope.alloc(&mut heap, Node::empty()).unwrap();
    assert_eq!(first, replacement.borrow(&heap).offset());
    assert!(
        pending
            .commit(&mut heap, |_, _| panic!("expired VM operation"))
            .is_none()
    );
    let current = replacement.observe(&heap);
    let edge = scope.alloc(&mut heap, Leaf(49)).unwrap();
    for stale in [saved, local_copy] {
        assert_expired_owner(&mut heap, &scope, stale, &edge);
    }
    assert!(current.borrow(&heap).unwrap().read(|n| n.next.is_null()));
    current
        .try_store_field(&mut heap, &edge, otter_gc::gc_field!(Node, next))
        .unwrap();
    assert_eq!(
        current.borrow(&heap).unwrap().read(|n| n.next.offset()),
        edge.borrow(&heap).offset()
    );
    let old = original.observe(&heap);
    heap.collect_full(&mut |_| {}).unwrap();
    assert!(old.borrow(&heap).is_none());
    assert!(original.read(&heap, |n| n.next.is_null()));
}
