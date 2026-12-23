//! Worker messages must not carry branded persistent roots.

fn main() {
    let worker = otter_runtime::Worker::new().unwrap();
    let mut heap = otter_gc::GcHeap::new().unwrap();

    otter_gc::with_gc_session(&mut heap, |mut session| {
        let root = session
            .alloc(otter_gc::test_support::OpaqueLeaf { payload: 93 })
            .unwrap();
        worker.accepts_message(&root);
    });
}
