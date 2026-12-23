//! A root branded by one isolate must not be read through another
//! isolate's session.

fn main() {
    let mut left = otter_gc::GcHeap::new().unwrap();
    let mut right = otter_gc::GcHeap::new().unwrap();

    otter_gc::with_gc_session(&mut left, |mut left_session| {
        let root = left_session
            .alloc(otter_gc::test_support::OpaqueLeaf { payload: 93 })
            .unwrap();

        otter_gc::with_gc_session(&mut right, |right_session| {
            let _ = root.read(&right_session, |leaf| leaf.payload);
        });
    });
}
