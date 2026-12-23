//! Scope lifetime, shared local slots and relocation across stack overflow.

#![forbid(unsafe_code)]

use otter_gc::test_support::OpaqueLeaf;
use otter_gc::{EmptyRoots, GcHeap, HandleScope};

type Roots = otter_gc::Gc<OpaqueLeaf>;

#[test]
fn nested_handle_scopes_truncate_on_drop() {
    let mut heap = GcHeap::new().expect("heap");
    let outer = HandleScope::new(heap.handle_stack());
    let local = outer.local(heap.alloc(OpaqueLeaf { payload: 0 }).unwrap());
    assert_eq!(heap.handle_stack().len(), 1);
    {
        let inner = HandleScope::new(heap.handle_stack());
        let g_inner = heap.alloc(OpaqueLeaf { payload: 1 }).unwrap();
        let _l1 = inner.local(g_inner);
        let _l2 = inner.local(g_inner);
        let _l3 = inner.local(g_inner);
        assert_eq!(heap.handle_stack().len(), 4);
    }
    assert_eq!(heap.handle_stack().len(), 1, "inner scope did not truncate");
    assert_eq!(heap.read_payload(local.get(), |leaf| leaf.payload), 0);
    drop(outer);
    assert_eq!(heap.handle_stack().len(), 0);
}

#[test]
fn local_clone_shares_one_relocated_slot() {
    let mut heap = GcHeap::new().unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let local = scope.local(heap.alloc(OpaqueLeaf { payload: 17 }).unwrap());
    let alias = local.clone();
    let before = local.raw();
    assert_eq!(heap.handle_stack().len(), 1);
    heap.collect_minor(EmptyRoots).unwrap();
    assert_ne!(before, alias.raw());
    assert_eq!(alias.get(), local.get());
    assert_eq!(heap.read_payload(alias.get(), |leaf| leaf.payload), 17);
}

#[test]
fn overflow_and_embedder_roots_follow_minor_and_full_collections() {
    let mut heap = GcHeap::new().unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let locals: Vec<_> = (0..100)
        .map(|payload| scope.local(heap.alloc(OpaqueLeaf { payload }).unwrap()))
        .collect();
    let last = locals.last().unwrap();
    let before = last.raw();
    *heap.isolate_roots_mut::<Roots>() = last.get();
    heap.collect_minor(EmptyRoots).unwrap();
    assert_ne!(last.raw(), before);
    assert_eq!(heap.isolate_roots::<Roots>().unwrap().raw(), last.raw());
    heap.collect_full(&mut |_| {}).unwrap();
    assert_eq!(heap.isolate_roots::<Roots>().unwrap().raw(), last.raw());
    for (index, local) in locals.iter().enumerate() {
        assert_eq!(
            heap.read_payload(local.get(), |leaf| leaf.payload),
            index as u64
        );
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
    assert_eq!(heap.read_payload(moved, |body| body.payload), 71);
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
    assert_eq!(
        heap.read_payload(*arena.get(live).unwrap(), |leaf| leaf.payload),
        2
    );
}
