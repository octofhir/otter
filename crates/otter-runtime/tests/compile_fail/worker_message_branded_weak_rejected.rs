//! Worker messages must not carry branded weak handles.

fn main() {
    let worker = otter_runtime::Worker::new().unwrap();
    let mut heap = otter_gc::GcHeap::new().unwrap();

    otter_gc::with_gc_session(&mut heap, |mut session| {
        let weak = session
            .alloc(otter_gc::test_support::OpaqueLeaf { payload: 93 })
            .unwrap()
            .downgrade();
        worker.accepts_message(&weak);
    });
}
