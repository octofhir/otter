//! Regression tests for the contributor-facing escapable handle tier.

use otter_gc::test_support::OpaqueLeaf;
use otter_gc::{EscapableHandleScope, GcHeap, HandleScope};

#[test]
fn escapable_scope_preserves_one_local_in_parent_scope() {
    let mut heap = GcHeap::new().unwrap();
    heap.register_traceable::<OpaqueLeaf>();
    let stack = heap.handle_stack();

    let parent = HandleScope::new(stack);
    let escaped = {
        let inner = EscapableHandleScope::new(&parent);
        let local = inner.alloc(&mut heap, OpaqueLeaf { payload: 94 }).unwrap();
        inner.escape(&local)
    };

    assert_eq!(escaped.read(&heap, |leaf| leaf.payload), 94);
    assert_eq!(heap.handle_stack().len(), 1);
}

#[test]
#[should_panic(expected = "EscapableHandleScope::escape called twice")]
fn escapable_scope_rejects_second_escape() {
    let mut heap = GcHeap::new().unwrap();
    heap.register_traceable::<OpaqueLeaf>();
    let stack = heap.handle_stack();
    let parent = HandleScope::new(stack);

    let inner = EscapableHandleScope::new(&parent);
    let first = inner.alloc(&mut heap, OpaqueLeaf { payload: 95 }).unwrap();
    let second = inner.duplicate(&first);
    let _ = inner.escape(&first);
    let _ = inner.escape(&second);
}

#[test]
fn overflow_and_nested_clones_survive_outer_drop_and_collection() {
    let mut heap = GcHeap::new().unwrap();
    let outer = HandleScope::new(heap.handle_stack());
    let first = outer.alloc(&mut heap, OpaqueLeaf { payload: 23 }).unwrap();
    let before = first.borrow(&heap).offset();
    let nested = HandleScope::new(heap.handle_stack());
    let roots: Vec<_> = (0..129).map(|_| nested.duplicate(&first)).collect();
    let clone = roots[128].clone();
    drop(outer);
    assert_eq!(heap.handle_stack().len(), 130);
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    assert_ne!(clone.borrow(&heap).offset(), before);
    assert!(
        roots
            .iter()
            .all(|root| root.borrow(&heap).offset() == clone.borrow(&heap).offset())
    );
    drop(nested);
    assert!(heap.handle_stack().is_empty());
}
