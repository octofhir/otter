//! Allocation colors during a marking cycle: young cells stay white, since
//! the cycle never marks them, and old cells are born black, since nothing
//! visits them; their allocator barriers the edges they start with.

#![forbid(unsafe_code)]

use otter_gc::trace::{BodyTracer, ConcurrentSlotVisitor, SafeTraceable};
use otter_gc::{GcHeap, HandleScope, MarkColor};

struct Tag(#[allow(dead_code)] u64);
impl SafeTraceable for Tag {
    const TYPE_TAG: u8 = 0x70;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

struct ConcurrentTag(#[allow(dead_code)] u64);
impl SafeTraceable for ConcurrentTag {
    const TYPE_TAG: u8 = 0x71;
    const CONCURRENT_MARKING: bool = true;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
    fn trace_concurrent_snapshot(
        _snapshot: otter_gc::trace::ConcurrentSnapshot<'_, Self>,
        _v: &mut ConcurrentSlotVisitor<'_>,
    ) -> bool {
        true
    }
}

#[test]
fn old_allocation_during_marking_is_born_black() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Tag>();
    heap.register_traceable::<ConcurrentTag>();
    heap.set_gc_stress(0, false);
    heap.start_incremental_mark_phase(&mut |_| {}).unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let young = scope
        .alloc(&mut heap, Tag(0))
        .expect("young alloc during marking");
    let black = scope
        .alloc_old(&mut heap, ConcurrentTag(1))
        .expect("old alloc during marking");
    let other = scope
        .alloc_old(&mut heap, Tag(2))
        .expect("old alloc during marking");
    assert_eq!(young.borrow(&heap).mark_color(), MarkColor::White);
    assert!(young.borrow(&heap).is_young());
    assert_eq!(black.borrow(&heap).mark_color(), MarkColor::Black);
    assert_eq!(other.borrow(&heap).mark_color(), MarkColor::Black);
    heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
    heap.sweep_phase();
}
