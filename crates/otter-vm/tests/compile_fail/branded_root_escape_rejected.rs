//! A strong root obtained by upgrading a weak handle cannot leave the arena.
fn main() {
    let mut heap = otter_gc::GcHeap::new().unwrap();
    let _escaped = otter_gc::with_gc_session(&mut heap, |mut session| {
        let root = session
            .alloc(otter_gc::test_support::OpaqueLeaf { payload: 1 })
            .unwrap();
        root.downgrade().upgrade(&session).unwrap()
    });
}
