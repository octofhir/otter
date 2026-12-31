//! Dense splice edge relocation through moving and incremental collection.
//!
//! # Contents
//! - Young children moved left and right inside a remembered old slab.
//! - Already scanned old slabs re-grayed after either movement direction.
//!
//! # Invariants
//! - Child handles close before the measured collection; only array slots retain them.
//! - Splices reuse the old slab, avoiding a reservation that could mask a missing barrier.
//! - Incremental assertions precede finish-mark's root rescan.
//!
//! # See also
//! - `super::DenseSplice` mutates the slab through its GC owner.

#![forbid(unsafe_code)]

use super::*;
use crate::heap_read::inspect;
use otter_gc::raw::LocalTransfer as _;
use otter_gc::{EmptyRoots, HandleScope, MarkColor, SafeTraceable, SitePlacement};

struct Child {
    marker: u64,
}

impl SafeTraceable for Child {
    const TYPE_TAG: u8 = 0xe7;
    fn trace_slots_safe(&mut self, _visitor: &mut otter_gc::BodyTracer<'_>) {}
}

fn old_array(heap: &mut GcHeap, value: Value) -> JsArray {
    let mut values = vec![value; 32];
    from_values_with_roots(heap, &mut values, SitePlacement::Old, &mut |_| {}).unwrap()
}

fn marker(heap: &GcHeap, value: Value) -> u64 {
    let child = value.as_cell::<Child>().expect("live child");
    heap.read_payload(child, |body| body.marker)
}

#[test]
fn splice_moves_young_children_in_both_directions_inside_a_remembered_old_slab() {
    for (delete, insert, from, to) in [(0, 2, 8, 10), (2, 0, 10, 8)] {
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let array = scope.local(old_array(&mut heap, Value::undefined()), &heap);
        set_length(array.for_store(&heap), &mut heap, 16).unwrap();
        let before;
        {
            let children = HandleScope::new(heap.handle_stack());
            let child = children.local(heap.alloc(Child { marker: 719 }).unwrap(), &heap);
            before = child.for_store(&heap).raw().offset();
            let child_value = Value::from_cell(child.for_store(&heap).raw());
            set(array.for_store(&heap), &mut heap, from, child_value).unwrap();
        }
        let slab = array.read(&heap, |body| body.slab);
        inspect(&heap, slab, |pin| {
            assert!(!pin.is_young());
            assert!(pin.is_remembered());
        });
        let cycles = heap.gc_cycle_counts();
        let mut items = [Value::number_i32(7), Value::number_i32(8)];
        DenseSplice::prepare(array.for_store(&heap), &heap, insert, |_| Some((2, delete)))
            .expect("ordinary dense splice")
            .commit(&mut heap, &mut items[..insert], None, &mut |_| {})
            .unwrap();
        array.read(&heap, |body| {
            assert_eq!(body.slab, slab);
            assert!(body.element_cache_is_current(&heap));
        });
        assert_eq!(
            heap.gc_cycle_counts(),
            cycles,
            "splice must reuse the old slab"
        );
        heap.collect_minor(EmptyRoots).unwrap();
        let moved = get(array.for_store(&heap), &heap, to);
        assert_ne!(
            moved.as_raw_gc().unwrap().offset(),
            before,
            "the child really moved"
        );
        assert_eq!(marker(&heap, moved), 719);
        heap.collect_minor(EmptyRoots).unwrap();
        heap.collect_full(&mut |_| {}).unwrap();
        assert_eq!(marker(&heap, get(array.for_store(&heap), &heap, to)), 719);
    }
}

#[test]
fn splice_regrays_the_actual_old_slab_before_finish_mark() {
    for (delete, insert, to) in [(0, 2, 10), (2, 0, 8)] {
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let child = heap.alloc_old(Child { marker: 911 }).unwrap();
        let array = scope.local(old_array(&mut heap, Value::from_cell(child.raw())), &heap);
        set_length(array.for_store(&heap), &mut heap, 16).unwrap();
        let slab = array.read(&heap, |body| body.slab);
        heap.start_incremental_mark_phase(&mut |_| {}).unwrap();
        while heap.incremental_mark_step(1024) != 0 {}
        let color = |heap: &GcHeap| {
            array.read(heap, |body| {
                assert_eq!(body.slab, slab);
                inspect(heap, body.slab, |pin| pin.mark_color())
            })
        };
        assert_eq!(color(&heap), MarkColor::Black);
        assert!(!heap.marking().is_concurrent());
        let mut items = [Value::number_i32(7), Value::number_i32(8)];
        DenseSplice::prepare(array.for_store(&heap), &heap, insert, |_| Some((2, delete)))
            .expect("ordinary dense splice")
            .commit(&mut heap, &mut items[..insert], None, &mut |_| {})
            .unwrap();
        assert_eq!(
            color(&heap),
            MarkColor::Regray,
            "relocation must re-gray the slab, not just its array shell"
        );
        array.read(&heap, |body| {
            assert_eq!(body.slab, slab);
            assert_eq!(body.dense_len(), 16 - delete + insert);
            assert!(body.element_cache_is_current(&heap));
        });
        heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
        heap.sweep_phase();
        assert_eq!(marker(&heap, get(array.for_store(&heap), &heap, to)), 911);
    }
}
