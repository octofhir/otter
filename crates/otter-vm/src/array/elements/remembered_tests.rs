//! Remembered dense-array tracing regressions.
//!
//! # Contents
//! - Linear append scanning with geometric slab growth.
//! - Roots that evacuate a child before its remembered parent is traced.
//! - Prefix trimming, remembered fallback and slab handles across relocation.
//! - Generated element barriers on a previously clean old slab.
//! - In-place representation changes and overwrites remember only the slab.
//! - Arbitrary stores, bulk rewrites, truncation, and full marking.
//! - Pending values and receivers relocate during backing-store reservation.
//! - Full replacement of an old numeric slab retains each repeated young edge.
//!
//! # Invariants
//! - Every test keeps the old array in a handle scope across collections.
//! - Assertions inspect payloads after actual relocation, not only counters.
//!
//! # See also
//! - [`super::ElementSlabBody`]

#![forbid(unsafe_code)]

use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use crate::{Value, array};
use otter_gc::raw::LocalTransfer as _;
use otter_gc::{EmptyRoots, GcHeap, HandleScope, SafeTraceable};

struct Child {
    marker: u64,
}

impl SafeTraceable for Child {
    const TYPE_TAG: u8 = 0xe7;

    fn trace_slots_safe(&mut self, _visitor: &mut otter_gc::BodyTracer<'_>) {}
}

fn child_value(heap: &mut GcHeap, marker: u64) -> Value {
    Value::from_cell(heap.alloc(Child { marker }).expect("child").raw())
}

fn assert_marker(heap: &GcHeap, value: Value, marker: u64) {
    let child = value.as_cell::<Child>().expect("live child");
    assert_eq!(heap.read_payload(child, |body| body.marker), marker);
}

#[test]
fn young_slab_relocation_updates_old_owner_handle_and_traces_children() {
    let mut heap = GcHeap::new().expect("heap");
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let owner = scope.local(
        array::alloc_array_old_for_fixture(&mut heap).expect("old owner"),
        &heap,
    );
    let child = scope.local(
        heap.alloc(Child { marker: 317 }).expect("young child"),
        &heap,
    );
    let child_value = Value::from_cell(child.for_store(&heap).raw());
    array::push(owner.for_store(&heap), &mut heap, child_value).expect("tagged slab");
    let before = owner.read(&heap, |body| {
        assert!(heap.is_young(body.slab));
        body.slab.offset()
    });
    heap.collect_minor(EmptyRoots)
        .expect("real slab relocation");
    owner.read(&heap, |body| {
        assert_ne!(body.slab.offset(), before);
        assert!(body.element_cache_is_current(&heap));
    });
    assert_marker(&heap, array::get(owner.for_store(&heap), &heap, 0), 317);
    heap.collect_minor(EmptyRoots)
        .expect("second relocation and promotion");
    owner.read(&heap, |body| assert!(body.element_cache_is_current(&heap)));
    assert_marker(&heap, array::get(owner.for_store(&heap), &heap, 0), 317);
    // Growth adopts a fresh young slab into this old shell and repeats the
    // same handle/cache/barrier ownership, including copied tagged children.
    array::set(owner.for_store(&heap), &mut heap, 63, Value::number_i32(7)).expect("grow slab");
    heap.collect_minor(EmptyRoots)
        .expect("replacement slab relocation");
    owner.read(&heap, |body| assert!(body.element_cache_is_current(&heap)));
    assert_marker(&heap, array::get(owner.for_store(&heap), &heap, 0), 317);
    assert_eq!(
        array::get(owner.for_store(&heap), &heap, 63)
            .as_number()
            .unwrap()
            .as_f64(),
        7.0
    );
}

#[test]
fn trim_moves_only_the_private_prefix_and_preserves_remembered_children() {
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let owner = scope.local(
        array::alloc_array_old_for_fixture(&mut heap).unwrap(),
        &heap,
    );
    for marker in 0..6 {
        let value = child_value(&mut heap, marker);
        array::push(owner.for_store(&heap), &mut heap, value).unwrap();
    }
    let layout = |heap: &GcHeap| {
        owner.read(heap, |body| {
            assert!(body.element_cache_is_current(heap));
            (body.slab.offset(), body.dense_len(), body.dense_capacity())
        })
    };
    for marker in 0..2 {
        let (start, len, cap) = layout(&heap);
        let head = array::dense_shift(owner.for_store(&heap), &mut heap);
        assert_marker(&heap, head, marker);
        assert_eq!(
            layout(&heap),
            (start + size_of::<Value>() as u32, len - 1, cap - 1)
        );
        heap.collect_minor(EmptyRoots).unwrap();
    }

    // The slab is tenured now. Its remembered entry must keep the same
    // address, so removing the next head slides the tail in place.
    let young = child_value(&mut heap, 77);
    array::set(owner.for_store(&heap), &mut heap, 3, young).unwrap();
    let (start, len, cap) = layout(&heap);
    let head = array::dense_shift(owner.for_store(&heap), &mut heap);
    assert_marker(&heap, head, 2);
    assert_eq!(layout(&heap), (start, len - 1, cap));
    heap.collect_minor(EmptyRoots).unwrap();
    heap.collect_full(&mut |_| {}).unwrap();
    assert_eq!(layout(&heap).1, 3);
    for (index, marker) in [3, 4, 77].into_iter().enumerate() {
        assert_marker(
            &heap,
            array::get(owner.for_store(&heap), &heap, index),
            marker,
        );
    }
}

#[test]
fn tenured_slab_growth_remembers_copied_young_children() {
    let mut heap = GcHeap::new().expect("heap");
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let owner = scope.local(
        array::alloc_array_old_for_fixture(&mut heap).expect("old array"),
        &heap,
    );
    let child = child_value(&mut heap, 619);
    let before = child.as_raw_gc().expect("child handle");
    array::push(owner.for_store(&heap), &mut heap, child).expect("initial young slab");
    let old_capacity = owner.read(&heap, |body| body.dense_capacity());

    heap.set_tenure_all(true);
    array::set(
        owner.for_store(&heap),
        &mut heap,
        old_capacity,
        Value::number_i32(7),
    )
    .expect("grow into old space");
    heap.set_tenure_all(false);
    let slab = owner.read(&heap, |body| body.slab);
    // The new old slab must remember its child before the next collection.
    {
        let check = HandleScope::new(heap.handle_stack());
        let current = check.local(slab, &heap);
        assert!(!current.borrow(&heap).is_young());
        assert!(current.borrow(&heap).is_remembered());
    }
    heap.collect_minor(EmptyRoots)
        .expect("relocate copied child");
    let child = array::get(owner.for_store(&heap), &heap, 0);
    assert_ne!(child.as_raw_gc(), Some(before));
    assert_marker(&heap, child, 619);
    owner.read(&heap, |body| assert!(body.element_cache_is_current(&heap)));
}

#[test]
fn remembered_appends_scan_linear_slots_through_growth() {
    const COUNT: usize = 1024;
    let mut heap = GcHeap::new().expect("heap");
    // Growth must trace the pending child before it is installed in the slab.
    heap.set_gc_stress(1, false);
    let scope = HandleScope::new(heap.handle_stack());
    let array = scope.local(
        array::alloc_array_old_for_fixture(&mut heap).expect("array"),
        &heap,
    );
    let before = heap.gc_stats().minor_slots_scanned;

    for index in 0..COUNT {
        let value = child_value(&mut heap, index as u64);
        array::push(array.for_store(&heap), &mut heap, value).expect("append");
        heap.collect_minor(EmptyRoots).expect("moving collection");
    }

    let scanned = heap.gc_stats().minor_slots_scanned - before;
    assert!(
        scanned <= (COUNT * 8) as u64,
        "appending {COUNT} children must not re-trace each old prefix: {scanned} slots"
    );
    assert!(heap.gc_stats().minor_gc_cycles >= COUNT as u64);
    // Full marking must continue to walk clean old slots after dirty ranges
    // have been consumed by the preceding minor collections.
    heap.collect_full(&mut |_| {}).expect("full collection");
    for index in 0..COUNT {
        assert_marker(
            &heap,
            array::get(array.for_store(&heap), &heap, index),
            index as u64,
        );
    }
}

#[test]
fn remembered_slot_keeps_child_already_evacuated_by_root() {
    let mut heap = GcHeap::new().expect("heap");
    let scope = HandleScope::new(heap.handle_stack());
    let array = scope.local(
        array::alloc_array_old_for_fixture(&mut heap).expect("array"),
        &heap,
    );
    array::push(array.for_store(&heap), &mut heap, Value::undefined()).expect("reserve slot");
    let copied_offset;
    {
        let child_scope = HandleScope::new(heap.handle_stack());
        let child = child_scope.local(heap.alloc(Child { marker: 79 }).expect("child"), &heap);
        let original_offset = child.for_store(&heap).raw().offset();
        let child_value = Value::from_cell(child.for_store(&heap).raw());
        array::set(array.for_store(&heap), &mut heap, 0, child_value).expect("store child");
        heap.collect_minor(EmptyRoots).expect("first relocation");
        copied_offset = child.for_store(&heap).raw().offset();
        assert_ne!(copied_offset, original_offset);
        assert!(child.borrow(&heap).is_young());
        assert_marker(&heap, array::get(array.for_store(&heap), &heap, 0), 79);
    }

    // Only the array owns the child now; retaining the still-young dirty slot
    // from the first remembered trace is necessary to survive this move.
    heap.collect_minor(EmptyRoots).expect("second relocation");
    let value = array::get(array.for_store(&heap), &heap, 0);
    assert_ne!(value.as_raw_gc().expect("child").offset(), copied_offset);
    assert_marker(&heap, value, 79);
}

#[test]
fn dense_replacement_remembers_only_the_slab_even_when_widening() {
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    heap.set_tenure_all(true);
    let scope = HandleScope::new(heap.handle_stack());
    let owner = scope.local(
        array::from_elements_old_for_fixture(&mut heap, [Value::number_i32(1)]).unwrap(),
        &heap,
    );
    array::set_length(owner.for_store(&heap), &mut heap, 37).unwrap();
    heap.set_tenure_all(false);
    // The first replacement widens Int32 to Tagged. The second overwrites
    // an already tagged slot without changing any shell metadata.
    for marker in [710, 711] {
        let child = child_value(&mut heap, marker);
        let before = child.as_raw_gc();
        assert!(matches!(
            array::set_plain_dense_slot(owner.for_store(&heap), &mut heap, 0, child, true, None,),
            Ok(())
        ));
        assert!(!owner.borrow(&heap).is_remembered());
        owner.read(&heap, |body| {
            assert_eq!(body.length(), 37);
            assert_eq!(body.dense_len(), 1);
            assert!(body.element_cache_is_current(&heap));
            crate::heap_read::inspect(&heap, body.slab, |pin| {
                assert!(!pin.is_young());
                assert!(pin.is_remembered());
            });
        });
        heap.collect_minor(EmptyRoots).unwrap();
        let moved = array::get(owner.for_store(&heap), &heap, 0);
        assert_ne!(before, moved.as_raw_gc());
        assert_marker(&heap, moved, marker);
        heap.collect_minor(EmptyRoots).unwrap();
        assert_marker(&heap, array::get(owner.for_store(&heap), &heap, 0), marker);
    }
}

#[test]
fn remembered_ranges_follow_overwrites_bulk_rewrites_and_truncation() {
    let mut heap = GcHeap::new().expect("heap");
    let scope = HandleScope::new(heap.handle_stack());
    let array = scope.local(
        array::alloc_array_old_for_fixture(&mut heap).expect("array"),
        &heap,
    );
    for index in 0..16 {
        array::push(array.for_store(&heap), &mut heap, Value::number_i32(index))
            .expect("numeric prefix");
    }
    let first = child_value(&mut heap, 31);
    array::set(array.for_store(&heap), &mut heap, 3, first).expect("widen middle slot");
    let removed = child_value(&mut heap, 99);
    array::set(array.for_store(&heap), &mut heap, 14, removed).expect("distant dirty slot");
    let mut values = array::with_elements(array.for_store(&heap), &heap, |slots| slots.to_vec());
    values.rotate_left(1);
    array::write_dense_range(array.for_store(&heap), &mut heap, 0, &mut values).expect("rotate");
    array::set_length(array.for_store(&heap), &mut heap, 8).expect("truncate dirty suffix");
    array::set(array.for_store(&heap), &mut heap, 31, Value::undefined())
        .expect("grow copied slab");
    let last = child_value(&mut heap, 61);
    array::set(array.for_store(&heap), &mut heap, 29, last).expect("new slab dirty slot");

    heap.collect_minor(EmptyRoots).expect("moving collection");
    heap.collect_full(&mut |_| {}).expect("full collection");
    assert_marker(&heap, array::get(array.for_store(&heap), &heap, 2), 31);
    assert_marker(&heap, array::get(array.for_store(&heap), &heap, 29), 61);
    assert!(array::get(array.for_store(&heap), &heap, 13).is_undefined());
    assert_eq!(array::len(array.for_store(&heap), &heap), 32);
}

#[test]
fn indexed_reservation_forwards_both_operands_before_publishing_the_gap() {
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let array = array::alloc_array_with_roots(&mut heap, 0, &mut |_| {}).unwrap();
    let owner = scope.local(array, &heap);
    // This edge is kept alive solely by the store until the slab is installed.
    let child = child_value(&mut heap, 833);
    let before = (array.offset(), child.as_raw_gc().unwrap().offset());
    heap.set_gc_stress(1, false);
    let action = array::set_plain_dense_slot(array, &mut heap, 7, child, true, None);
    let Err(crate::element_feedback::StoreMiss::Reserve(index)) = action else {
        panic!("gap requires reservation")
    };
    assert_eq!(index, 7);
    array::finish_dense_reservation(array, &mut heap, index, child).unwrap();

    let current = owner.for_store(&heap);
    assert_ne!(current.offset(), before.0);
    let stored = array::get(current, &heap, 7);
    assert_ne!(stored.as_raw_gc().unwrap().offset(), before.1);
    assert_marker(&heap, stored, 833);
    assert_eq!(array::len(current, &heap), 8);
    assert!((0..7).all(|i| !array::has_own_element(current, &heap, i)));
    heap.collect_minor(EmptyRoots).unwrap();
    assert_marker(&heap, array::get(owner.for_store(&heap), &heap, 7), 833);
}

#[test]
fn fill_reservation_updates_the_pending_child_before_bulk_stores() {
    let mut heap = GcHeap::new().expect("heap");
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let owner = scope.local(
        array::alloc_array_old_for_fixture(&mut heap).expect("old array"),
        &heap,
    );
    let child = scope.local(
        heap.alloc(Child { marker: 719 }).expect("pending child"),
        &heap,
    );
    let before = child.for_store(&heap).raw().offset();
    let cycles = heap.gc_cycle_counts();
    // The next backing-store allocation, inside the real fill helper, collects.
    heap.set_gc_stress(1, false);
    let child_value = Value::from_cell(child.for_store(&heap).raw());
    array::fill_dense_range_with_roots(
        owner.for_store(&heap),
        &mut heap,
        0,
        128,
        child_value,
        &mut |_| {},
    )
    .expect("collecting fill reservation");
    assert!(heap.gc_cycle_counts().0 > cycles.0);
    assert_ne!(
        child.for_store(&heap).raw().offset(),
        before,
        "the pending child actually moved"
    );
    for index in 0..128 {
        let value = array::get(owner.for_store(&heap), &heap, index);
        assert_eq!(value.as_raw_gc().unwrap(), child.for_store(&heap).raw());
        assert_marker(&heap, value, 719);
    }
    heap.collect_minor(EmptyRoots).expect("bulk-write barrier");
    assert_marker(&heap, array::get(owner.for_store(&heap), &heap, 127), 719);
}

#[test]
fn repeated_replacement_remembers_all_slots_after_numeric_to_tagged_widening() {
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let owner = scope.local(
        array::from_values_with_roots(
            &mut heap,
            &mut [Value::number_i32(7); 130],
            otter_gc::SitePlacement::Old,
            &mut |_| {},
        )
        .unwrap(),
        &heap,
    );
    let slab = owner.read(&heap, |body| body.slab);
    assert!(!heap.is_young(slab));
    let child = child_value(&mut heap, 370);
    let before = child.as_raw_gc().unwrap().offset();
    array::fill_dense_range_with_roots(
        owner.for_store(&heap),
        &mut heap,
        0,
        130,
        child,
        &mut |_| {},
    )
    .unwrap();
    owner.read(&heap, |body| {
        assert_eq!(body.slab, slab);
        assert!(body.element_cache_is_current(&heap));
        heap.read_payload(body.slab, |data| {
            assert_eq!((data.dirty_start, data.dirty_end), (0, 130));
        });
    });
    heap.collect_minor(EmptyRoots).unwrap();
    let arr = owner.for_store(&heap);
    let moved = array::get(arr, &heap, 0);
    assert_ne!(moved.as_raw_gc().unwrap().offset(), before);
    assert_marker(&heap, moved, 370);
    array::with_elements(arr, &heap, |view| {
        assert_eq!(view.len(), 130);
        assert!(view.iter().all(|value| value == moved));
    });
}

#[test]
fn generated_store_remembers_the_typed_slab_and_relocates_only_the_dirty_slot() {
    use crate::heap_read::CurrentMutation as _;
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    heap.set_tenure_all(true);
    let scope = HandleScope::new(heap.handle_stack());
    let owner = scope.local(
        array::from_elements_old_for_fixture(&mut heap, [Value::undefined(); 32]).unwrap(),
        &heap,
    );
    heap.set_tenure_all(false);
    // Consume the full dirty range established during initialization.
    let transient = child_value(&mut heap, 12);
    array::set(owner.for_store(&heap), &mut heap, 0, transient).unwrap();
    array::set(owner.for_store(&heap), &mut heap, 0, Value::undefined()).unwrap();
    heap.collect_minor(EmptyRoots).unwrap();
    let slot = 21usize;
    array::set_length(owner.for_store(&heap), &mut heap, slot).unwrap();
    let child = child_value(&mut heap, 713);
    let slab = owner.read(&heap, |body| body.slab);
    // Emulate a native store immediately followed by its runtime stub.
    // Only the stub receives the child as a traced value.
    let base = heap.install_words(
        slab,
        (),
        (slot, child.to_bits()),
        |_, words, (), (slot, bits)| {
            words[slot] = bits;
            words.as_ptr().addr()
        },
    );
    crate::runtime_stubs::element_write_barrier_mutating(
        &mut heap,
        base as u64,
        slot as u64,
        child.to_bits(),
    );
    // Both native backends publish the extended prefix after the call.
    heap.edit_current(slab, slot + 1, |body, len| body.set_len(len));
    heap.edit_current(owner.for_store(&heap), slot + 1, |body, len| {
        body.dense_len.set(len as u32);
        body.set_length(len);
    });
    crate::heap_read::inspect(&heap, slab, |pin| {
        assert!(pin.is_remembered());
        pin.read(|body| assert_eq!((body.dirty_start, body.dirty_end), (21, 22)));
    });
    let before = child.as_raw_gc();
    heap.collect_minor(EmptyRoots).unwrap();
    let moved = array::get(owner.for_store(&heap), &heap, slot);
    assert_ne!(before, moved.as_raw_gc());
    assert_marker(&heap, moved, 713);
}
