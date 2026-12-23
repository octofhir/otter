//! Scope lifetime, shared local slots and relocation across stack overflow.

#![forbid(unsafe_code)]

use otter_gc::test_support::OpaqueLeaf;
use otter_gc::{EmptyRoots, GcHeap, HandleScope};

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
    heap.set_embedder_root(0, before);
    heap.collect_minor(EmptyRoots).unwrap();
    assert_ne!(last.raw(), before);
    assert_eq!(heap.embedder_root(0), last.raw());
    heap.collect_full(&mut |_| {}).unwrap();
    assert_eq!(heap.embedder_root(0), last.raw());
    for (index, local) in locals.iter().enumerate() {
        assert_eq!(
            heap.read_payload(local.get(), |leaf| leaf.payload),
            index as u64
        );
    }
}
