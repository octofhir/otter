//! Chrome DevTools `.heapsnapshot` writer — structural validity
//! check.

#![forbid(unsafe_code)]

use otter_gc::devtools_snapshot::write_heap_snapshot;
use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, HandleScope};

struct Cell {
    next: Gc<Cell>,
}
impl SafeTraceable for Cell {
    const TYPE_TAG: u8 = 0xA0;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.next);
    }
}

#[test]
fn snapshot_emits_chrome_devtools_format() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Cell>();
    let scope = HandleScope::new(heap.handle_stack());
    heap.set_gc_stress(0, false);
    let leaf = scope.alloc(&mut heap, Cell { next: Gc::null() }).unwrap();
    let node = scope
        .alloc_old(&mut heap, Cell { next: Gc::null() })
        .unwrap();
    // Mix both large-object spaces with the two regular generations.
    let large = scope
        .alloc_trailing(&mut heap, Cell { next: Gc::null() }, otter_gc::PAGE_SIZE)
        .unwrap();
    let old_large = scope
        .alloc_old_trailing(&mut heap, Cell { next: Gc::null() }, otter_gc::PAGE_SIZE)
        .unwrap();
    node.store_field(&mut heap, &leaf, otter_gc::gc_field!(Cell, next));

    let mut bytes = Vec::new();
    write_heap_snapshot(&mut heap, &mut bytes).expect("write snapshot");
    let parsed: serde_json::Value = serde_json::from_slice(&bytes).expect("parse");

    // Header.
    let meta = &parsed["snapshot"]["meta"];
    assert!(meta["node_fields"].is_array(), "missing node_fields");
    assert!(meta["edge_fields"].is_array(), "missing edge_fields");

    let node_count = parsed["snapshot"]["node_count"]
        .as_u64()
        .expect("node_count");
    assert_eq!(node_count, 5, "four cells plus the synthetic root");

    // Node array length must equal `node_count * 7`.
    let nodes = parsed["nodes"].as_array().expect("nodes array");
    assert_eq!(nodes.len() as u64, node_count * 7);

    // Edges array is multiple of 3.
    let edges = parsed["edges"].as_array().expect("edges array");
    assert!(
        edges.len().is_multiple_of(3),
        "edges count not a multiple of 3"
    );
    assert_eq!(edges.len(), 3, "node should point to its leaf");
    let target = edges[2].as_u64().expect("edge target");
    assert_eq!(target % 7, 0, "edge target must align to a node row");
    let mut offsets = [&leaf, &node, &large, &old_large].map(|root| root.borrow(&heap).offset());
    let expected = offsets[0];
    offsets.sort_unstable();
    let row = 1 + offsets.binary_search(&expected).unwrap();
    assert_eq!(
        target,
        (row * 7) as u64,
        "edge must resolve to the leaf in cage order"
    );

    // String table is non-empty (canonical "" plus our names).
    let strings = parsed["strings"].as_array().expect("strings array");
    assert!(strings.len() >= 2, "string table too small");
}
