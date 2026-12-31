//! `HeapSnapshot` records every parent → child edge in a 3-node
//! cycle and `retained_size(root)` covers all three nodes when
//! the cycle's only entry point is `root`.
//!
//! # See also
//!
//! - GC architecture plan §7 ("Leak diagnosis"), §1.2 NF6.
//! - Task 74 — GC stats, heap snapshot, retained-size walker.

#![forbid(unsafe_code)]

use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, HandleScope, Local};

#[derive(Debug)]
struct Node {
    next: Gc<Node>,
}

impl SafeTraceable for Node {
    const TYPE_TAG: u8 = 0x41;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.next);
    }
}

/// Mutate `parent.next` to point at `child` and inform the
/// barrier of the store. Used to close the cycle.
fn link(heap: &mut GcHeap, parent: &Local<'_, Node>, child: &Local<'_, Node>) {
    parent.store_field(heap, child, otter_gc::gc_field!(Node, next));
}

#[test]
fn snapshot_walks_cycle_and_attributes_retained_size() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Node>();

    let scope = HandleScope::new(heap.handle_stack());
    let a = scope.alloc(&mut heap, Node { next: Gc::null() }).unwrap();
    let b = scope.alloc(&mut heap, Node { next: Gc::null() }).unwrap();
    let c = scope.alloc(&mut heap, Node { next: Gc::null() }).unwrap();
    link(&mut heap, &a, &b);
    link(&mut heap, &b, &c);
    link(&mut heap, &c, &a);
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();

    let root = c.read(&heap, |node| node.next.raw());
    assert_eq!(root.offset(), a.borrow(&heap).offset());
    let snap = heap.snapshot(&[root]);

    assert_eq!(snap.objects.len(), 3, "expected three live nodes");
    assert_eq!(snap.edges.len(), 3, "expected three edges in cycle");

    let edge_set: std::collections::HashSet<(u32, u32)> = snap
        .edges
        .iter()
        .map(|(p, c)| (p.offset(), c.offset()))
        .collect();
    let [a, b, c] = [&a, &b, &c].map(|node| node.borrow(&heap).offset());
    assert_eq!(
        edge_set,
        std::collections::HashSet::from([(a, b), (b, c), (c, a)])
    );

    let total_self_size: usize = snap.objects.iter().map(|o| o.self_size).sum();
    let retained = snap.retained_size(root);
    assert_eq!(
        retained, total_self_size,
        "single-root cycle: retained_size(root) == sum of all self_size"
    );

    let by_type = snap.group_by_type();
    assert_eq!(by_type[Node::TYPE_TAG as usize], total_self_size);
}
