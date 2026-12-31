//! Scope lifetime, shared local slots and relocation across stack overflow.

#![forbid(unsafe_code)]

use otter_gc::test_support::OpaqueLeaf;
use otter_gc::{EmptyRoots, GcHeap, HandleScope};

type Roots = otter_gc::Gc<OpaqueLeaf>;

#[test]
fn nested_handle_scopes_truncate_on_drop() {
    let mut heap = GcHeap::new().expect("heap");
    let outer = HandleScope::new(heap.handle_stack());
    let local = outer.alloc(&mut heap, OpaqueLeaf { payload: 0 }).unwrap();
    assert_eq!(heap.handle_stack().len(), 1);
    {
        let inner = HandleScope::new(heap.handle_stack());
        let first = inner.alloc(&mut heap, OpaqueLeaf { payload: 1 }).unwrap();
        let second = inner.duplicate(&first);
        let _third = inner.duplicate(&second);
        assert_eq!(heap.handle_stack().len(), 4);
    }
    assert_eq!(heap.handle_stack().len(), 1, "inner scope did not truncate");
    assert_eq!(local.read(&heap, |leaf| leaf.payload), 0);
    drop(outer);
    assert_eq!(heap.handle_stack().len(), 0);
}

#[test]
fn local_clone_shares_one_relocated_slot() {
    let mut heap = GcHeap::new().unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let local = scope.alloc(&mut heap, OpaqueLeaf { payload: 17 }).unwrap();
    let other = GcHeap::new().unwrap();
    let foreign = HandleScope::new(other.handle_stack());
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        foreign.duplicate(&local);
    }));
    assert!(failed.is_err());
    assert!(other.handle_stack().is_empty());
    let alias = local.clone();
    let before = local.borrow(&heap).offset();
    assert_eq!(heap.handle_stack().len(), 1);
    heap.collect_minor(EmptyRoots).unwrap();
    assert_ne!(before, alias.borrow(&heap).offset());
    assert_eq!(alias.borrow(&heap).offset(), local.borrow(&heap).offset());
    assert_eq!(alias.read(&heap, |leaf| leaf.payload), 17);
}

#[test]
fn overflow_and_embedder_roots_follow_minor_and_full_collections() {
    let mut heap = GcHeap::new().unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let locals: Vec<_> = (0..100)
        .map(|payload| scope.alloc(&mut heap, OpaqueLeaf { payload }).unwrap())
        .collect();
    let last = locals.last().unwrap();
    let before = last.borrow(&heap).offset();
    last.store_as_root(&mut heap);
    heap.collect_minor(EmptyRoots).unwrap();
    assert_ne!(last.borrow(&heap).offset(), before);
    assert_eq!(
        heap.isolate_roots::<Roots>().unwrap().offset(),
        last.borrow(&heap).offset()
    );
    heap.collect_full(&mut |_| {}).unwrap();
    assert_eq!(
        heap.isolate_roots::<Roots>().unwrap().offset(),
        last.borrow(&heap).offset()
    );
    for (index, local) in locals.iter().enumerate() {
        assert_eq!(local.read(&heap, |leaf| leaf.payload), index as u64);
    }
}

#[test]
fn conflicting_root_layout_cannot_replace_a_live_set() {
    #[derive(Default)]
    struct Second;
    impl otter_gc::RootStorage for Second {
        fn mark(&self, _: &mut dyn FnMut(otter_gc::GcEdge)) {}
        fn relocate(&mut self, _: &mut otter_gc::RootRelocator<'_>) {}
    }

    let mut heap = GcHeap::new().unwrap();
    let leaf = heap.alloc(OpaqueLeaf { payload: 71 }).unwrap();
    *heap.isolate_roots_mut::<Roots>() = leaf;
    assert!(heap.isolate_roots::<Second>().is_none());
    let conflict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        heap.isolate_roots_mut::<Second>();
    }));
    assert!(conflict.is_err());
    heap.collect_minor(EmptyRoots).unwrap();
    let moved = *heap.isolate_roots::<Roots>().unwrap();
    assert_ne!(moved, leaf);
    assert_leaf(&heap, moved, 71);
}

#[test]
fn dense_root_arena_relocates_live_records_after_swap_removal() {
    type Arena = otter_gc::root_arena::RootArena<Roots>;
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let first = heap.alloc(OpaqueLeaf { payload: 1 }).unwrap();
    let last = heap.alloc(OpaqueLeaf { payload: 2 }).unwrap();
    let arena = heap.isolate_roots_mut::<Arena>();
    let removed = arena.insert(first);
    let live = arena.insert(last);
    arena.remove(removed).unwrap();
    heap.collect_minor(EmptyRoots).unwrap();
    let moved = *heap.isolate_roots::<Arena>().unwrap().get(live).unwrap();
    assert_ne!(last, moved);
    heap.collect_full(&mut |_| {}).unwrap();
    let arena = heap.isolate_roots::<Arena>().unwrap();
    assert!(arena.get(removed).is_none());
    assert_leaf(&heap, *arena.get(live).unwrap(), 2);
}

// An arena slot is checked against the independently enumerated live
// bodies. It never supplies the address of a payload to dereference.
fn assert_leaf(heap: &GcHeap, slot: Roots, expected: u64) {
    let mut matched = false;
    heap.for_each_live_body(|_, body| {
        if body.raw() == slot.raw() {
            assert_eq!(body.downcast::<OpaqueLeaf>().unwrap().payload, expected);
            matched = true;
        }
    });
    assert!(matched, "arena slot points outside live cells");
}
