//! Regression tests for the contributor-facing escapable handle tier.

use otter_gc::test_support::OpaqueLeaf;
use otter_gc::{EscapableHandleScope, GcHeap, HandleScope};

#[test]
fn escapable_scope_preserves_one_local_in_parent_scope() {
    let mut heap = GcHeap::new().unwrap();
    heap.register_traceable::<OpaqueLeaf>();
    let gc = heap.alloc(OpaqueLeaf { payload: 94 }).unwrap();
    let stack = heap.handle_stack();

    let parent = HandleScope::new(stack);
    let escaped = {
        let inner = EscapableHandleScope::new(&parent);
        let local = inner.local(gc);
        inner.escape(&local)
    };

    assert_eq!(escaped.get().offset(), gc.offset());
    assert_eq!(parent.local(gc).get().offset(), gc.offset());
}

#[test]
#[should_panic(expected = "EscapableHandleScope::escape called twice")]
fn escapable_scope_rejects_second_escape() {
    let mut heap = GcHeap::new().unwrap();
    heap.register_traceable::<OpaqueLeaf>();
    let gc = heap.alloc(OpaqueLeaf { payload: 95 }).unwrap();
    let stack = heap.handle_stack();
    let parent = HandleScope::new(stack);

    let inner = EscapableHandleScope::new(&parent);
    let first = inner.local(gc);
    let second = inner.local(gc);
    let _ = inner.escape(&first);
    let _ = inner.escape(&second);
}

#[test]
fn overflow_and_nested_clones_survive_outer_drop_and_collection() {
    let mut heap = GcHeap::new().unwrap();
    let outer = HandleScope::new(heap.handle_stack());
    let gc = heap.alloc(OpaqueLeaf { payload: 23 }).unwrap();
    let first = outer.local(gc);
    let nested = HandleScope::new(heap.handle_stack());
    let roots: Vec<_> = (0..129).map(|_| nested.local(first.get())).collect();
    let clone = roots[128].clone();
    drop(outer);
    assert_eq!(heap.handle_stack().len(), 130);
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    assert_ne!(clone.get().offset(), gc.offset());
    assert!(
        roots
            .iter()
            .all(|root| root.get().offset() == clone.get().offset())
    );
    drop(nested);
    assert!(heap.handle_stack().is_empty());
}

#[test]
#[should_panic(expected = "handle heap was dropped")]
fn a_local_cannot_be_read_after_the_heap_dies() {
    let mut heap = GcHeap::new().unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let local = scope.local(heap.alloc(OpaqueLeaf { payload: 19 }).unwrap());
    drop(heap);
    let _ = local.get();
}
