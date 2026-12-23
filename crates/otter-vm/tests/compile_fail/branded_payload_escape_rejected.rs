//! Payload borrows must end before another allocation can move a body.
fn main() {
    let mut heap = otter_gc::GcHeap::new().unwrap();
    otter_gc::with_gc_session(&mut heap, |mut session| {
        let root = session
            .alloc(otter_gc::test_support::OpaqueLeaf { payload: 1 })
            .unwrap();
        let _borrowed = root.read(&session, |body| body);
    });
}
