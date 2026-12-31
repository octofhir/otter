//! Dense append representation changes, effect-free misses and remembered edges.
//!
//! # Contents
//! - Hole filling, numeric bit preservation and terminal tagged widening.
//! - Repeated interval writes across bitmap boundaries, including full replacement.
//! - In-place young growth preserves holes and refuses a nonterminal slab.
//! - Oversized copying growth publishes and traces only its live elements.
//! - Full-buffer, logical-gap and exotic-state refusal without writes.
//! - An old slab retaining an otherwise unrooted young child through collection.
//!
//! # Invariants
//! - Moving values are built and reread through production handle scopes.
//! - The child handle scope ends before collection; only its array edge remains.
//!
//! # See also
//! - [`super`] owns append publication and both generational barriers.

#![forbid(unsafe_code)]

use super::*;
use crate::array::{self, DenseElementKind};
use crate::heap_read::inspect;
use crate::{Interpreter, NativeCallInfo, NativeCtx, NativeError};

fn check_cache(array: JsArray, heap: &GcHeap, expected: DenseElementKind) {
    heap.read_payload(array, |body| {
        assert!(body.element_cache_is_current(heap));
        assert_eq!(body.dense_kind(), expected);
    });
}

#[test]
fn repeated_fill_updates_only_covered_words_and_preserves_widening() {
    use DenseElementKind::{HoleyDouble, HoleyInt32, PackedDouble, PackedInt32, Tagged};
    let mut heap = GcHeap::new().unwrap();
    let arr = array::from_elements_old_for_fixture(&mut heap, [Value::number_i32(3); 256]).unwrap();
    array::set_length(arr, &mut heap, 131).unwrap();
    let mut expected = vec![Value::number_i32(3); 131];
    for (start, end, value, kind) in [
        (1, 130, Value::hole(), HoleyInt32),
        (63, 193, Value::hole(), HoleyInt32),
        (64, 129, Value::number_i32(7), HoleyInt32),
        (1, 193, Value::number_i32(-5), PackedInt32),
        (62, 132, Value::hole(), HoleyInt32),
        (0, 194, Value::number_f64(-0.0), PackedDouble),
        (65, 191, Value::hole(), HoleyDouble),
        (64, 129, Value::number_i32(9), HoleyDouble),
        (129, 195, Value::number_f64(1.25), PackedDouble),
        (1, 195, Value::hole(), HoleyDouble),
        (0, 200, Value::boolean(true), Tagged),
        (63, 193, Value::hole(), Tagged),
        (0, 201, Value::number_i32(5), Tagged),
    ] {
        array::fill_dense_range_with_roots(arr, &mut heap, start, end, value, &mut |_| {}).unwrap();
        expected.resize(expected.len().max(end), Value::hole());
        expected[start..end].fill(value);
        check_cache(arr, &heap, kind);
        array::with_elements(arr, &heap, |view| {
            assert!(
                view.iter()
                    .map(Value::to_bits)
                    .eq(expected.iter().map(|v| v.to_bits()))
            );
            if let Some(count) = view.present_count() {
                assert_eq!(count, expected.iter().filter(|v| !v.is_hole()).count());
            }
        });
    }
}

#[test]
fn append_preserves_holes_numeric_bits_and_tagged_widening() {
    let mut heap = GcHeap::new().unwrap();
    let array = array::from_elements_old_for_fixture(
        &mut heap,
        [Value::number_f64(-0.0), Value::number_f64(f64::NAN)],
    )
    .unwrap();
    let _ = array::pop(array, &mut heap);
    assert_eq!(
        try_push_without_collection(array, &mut heap, Value::hole()),
        Some(2)
    );
    check_cache(array, &heap, DenseElementKind::HoleyDouble);
    let _ = array::pop(array, &mut heap);
    assert_eq!(
        try_push_without_collection(array, &mut heap, Value::number_f64(f64::NAN)),
        Some(2)
    );
    check_cache(array, &heap, DenseElementKind::PackedDouble);
    assert_eq!(
        array::get(array, &heap, 0).as_f64().unwrap().to_bits(),
        (-0.0f64).to_bits()
    );
    assert!(array::get(array, &heap, 1).as_f64().unwrap().is_nan());
    // Growth uses the same append owner, including its numeric-to-tagged change.
    array::push(array, &mut heap, Value::boolean(true)).unwrap();
    check_cache(array, &heap, DenseElementKind::Tagged);
    assert_eq!(array::get(array, &heap, 2), Value::boolean(true));
    assert_eq!(
        array::get(array, &heap, 0).as_f64().unwrap().to_bits(),
        (-0.0f64).to_bits()
    );
    assert!(array::get(array, &heap, 1).as_f64().unwrap().is_nan());
}

#[test]
fn large_growth_publishes_live_words_before_tracing() {
    let mut vm = Interpreter::new().unwrap();
    let count = otter_gc::page::LARGE_OBJECT_THRESHOLD / 9;
    vm.with_handle_scope(|vm, scope| {
        let mut values: Vec<_> = (0..count)
            .map(|index| {
                if index == 1 {
                    Value::hole()
                } else {
                    Value::number_i32(7)
                }
            })
            .collect();
        let array = vm.alloc_array_from_pending(&mut values).unwrap();
        let array = vm.scoped_value(scope, Value::array(array));
        vm.with_handle_scope(|vm, inner| {
            let child = vm.scoped_object_bare(inner).unwrap();
            let marker = vm.scoped_value(inner, Value::number_i32(91));
            vm.scoped_set(inner, child, "marker", marker).unwrap();
            vm.scoped_set_index(inner, array, count, child).unwrap();
        });
        let final_value = vm.scoped_value(scope, Value::number_f64(-0.0));
        vm.scoped_set_index(scope, array, count + 1, final_value)
            .unwrap();
        vm.force_gc().unwrap();

        let array = vm.escape_scoped(array).as_array().unwrap();
        let heap = vm.gc_heap();
        heap.read_payload(array, |body| {
            assert!(body.dense_capacity() > body.dense_len());
            assert_eq!(body.dense_kind(), DenseElementKind::Tagged);
            assert!(body.element_cache_is_current(heap));
            let size = inspect(heap, body.slab, |pin| pin.size_bytes());
            assert!(size as usize > otter_gc::page::LARGE_OBJECT_THRESHOLD);
        });
        assert!(!array::has_own_element(array, heap, 1));
        assert!(!array::has_own_element(array, heap, count + 2));
        assert_eq!(array::get(array, heap, count - 1).as_i32(), Some(7));
        let child = array::get(array, heap, count).as_object().unwrap();
        assert_eq!(
            crate::object::get(child, heap, "marker").and_then(Value::as_i32),
            Some(91)
        );
        assert_eq!(
            array::get(array, heap, count + 1)
                .as_f64()
                .unwrap()
                .to_bits(),
            (-0.0f64).to_bits()
        );
    });
}

#[test]
fn misses_preserve_the_full_buffer_gap_and_readonly_receiver() {
    let mut heap = GcHeap::new().unwrap();
    let array = array::from_elements_old_for_fixture(&mut heap, [Value::number_i32(3)]).unwrap();
    while array::len(array, &heap) < heap.read_payload(array, |body| body.dense_capacity()) {
        array::push(array, &mut heap, Value::number_i32(4)).unwrap();
    }
    let before = heap.read_payload(array, |body| body.dense_values(&heap));
    assert_eq!(
        try_push_without_collection(array, &mut heap, Value::boolean(true)),
        None
    );
    assert_eq!(
        heap.read_payload(array, |body| body.dense_values(&heap)),
        before
    );
    let _ = array::pop(array, &mut heap);
    array::set_length(array, &mut heap, 1 << 21).unwrap();
    let dense = heap.read_payload(array, |body| body.dense_values(&heap));
    assert_eq!(
        try_push_without_collection(array, &mut heap, Value::boolean(true)),
        None
    );
    assert_eq!(array::len(array, &heap), 1 << 21);
    assert_eq!(
        heap.read_payload(array, |body| body.dense_values(&heap)),
        dense
    );
    array::set_length(array, &mut heap, 0).unwrap();
    array::set_length_writable(array, &mut heap, false).unwrap();
    assert_eq!(
        try_push_without_collection(array, &mut heap, Value::boolean(true)),
        None
    );
    assert_eq!(array::len(array, &heap), 0);
    assert!(!array::length_writable(array, &heap));
    check_cache(array, &heap, DenseElementKind::PackedInt32);
}

#[test]
fn last_young_slab_append_extends_the_same_cell_and_moves_its_bitmap() {
    let mut vm = Interpreter::new().unwrap();
    vm.gc_heap_mut().set_gc_stress(0, false);
    vm.force_gc().unwrap();
    vm.with_handle_scope(|vm, scope| {
        let make_full = |vm: &mut Interpreter| {
            let array = vm.scoped_array(scope, 0).unwrap();
            let value = vm.scoped_value(scope, Value::number_f64(-0.0));
            vm.scoped_set_index(scope, array, 128, value).unwrap();
            array
        };
        let array = make_full(vm);
        let current = vm.escape_scoped(array).as_array().unwrap();
        let slab = vm.gc_heap().read_payload(current, |body| {
            assert_eq!(body.dense_capacity(), 129);
            body.slab
        });
        let old_size = inspect(vm.gc_heap(), slab, |pin| pin.size_bytes());
        let tag = usize::from(elements::ELEMENT_SLAB_BODY_TYPE_TAG);
        let before_row = vm.gc_heap_mut().gc_stats().by_type[tag];
        let before = vm.gc_heap().gc_cycle_counts();
        assert_eq!(
            try_push_without_collection(current, vm.gc_heap_mut(), Value::number_f64(1.25)),
            Some(130)
        );
        assert_eq!(vm.gc_heap().gc_cycle_counts(), before);
        vm.gc_heap().read_payload(current, |body| {
            assert_eq!(body.slab, slab);
            assert!(body.dense_capacity() > 129);
            assert!(body.element_cache_is_current(vm.gc_heap()));
        });
        let new_size = inspect(vm.gc_heap(), slab, |pin| pin.size_bytes());
        let after_row = vm.gc_heap_mut().gc_stats().by_type[tag];
        assert_eq!(after_row.alloc_count_total, before_row.alloc_count_total);
        assert_eq!(
            after_row.alloc_bytes_total - before_row.alloc_bytes_total,
            u64::from(new_size - old_size)
        );

        let blocked = make_full(vm);
        let blocker = vm.scoped_object_bare(scope).unwrap();
        let blocked = vm.escape_scoped(blocked).as_array().unwrap();
        assert_eq!(
            try_push_without_collection(blocked, vm.gc_heap_mut(), Value::number_f64(1.25)),
            None
        );
        assert_eq!(array::len(blocked, vm.gc_heap()), 129);
        assert!(vm.escape_scoped(blocker).as_object().is_some());
        vm.force_gc().unwrap();

        let moved = vm.escape_scoped(array).as_array().unwrap();
        let heap = vm.gc_heap();
        heap.read_payload(moved, |body| {
            assert_ne!(body.slab, slab);
            assert!(body.element_cache_is_current(heap));
        });
        check_cache(moved, heap, DenseElementKind::HoleyDouble);
        for index in [0, 63, 64, 127] {
            assert!(!array::has_own_element(moved, heap, index));
        }
        assert_eq!(
            array::get(moved, heap, 128).as_f64().unwrap().to_bits(),
            (-0.0f64).to_bits()
        );
        assert_eq!(array::get(moved, heap, 129).as_f64(), Some(1.25));
    });
}

#[test]
fn old_slab_append_remembers_a_child_after_its_handle_scope_ends() {
    let mut interp = Interpreter::new().unwrap();
    interp.gc_heap_mut().set_gc_stress(0, true);
    NativeCtx::with_host_context(&mut interp, NativeCallInfo::default_call(), None, |ctx| {
        ctx.scope(|mut scope| {
            let array = scope.array(0)?;
            let initial = scope.number(1.0);
            scope.set_index(array, 0, initial)?;
            scope.with_turn_parts(|interp, _| interp.force_gc().unwrap());
            let old_child = scope.scope(|mut child_scope| {
                let child = child_scope.object()?;
                let marker = child_scope.number(731.0);
                child_scope.set(child, "marker", marker)?;
                let offset = child_scope.with_turn_parts(|interp, _| {
                    let array = interp.escape_scoped(array).as_array().unwrap();
                    let child = interp.escape_scoped(child);
                    assert_eq!(
                        try_push_without_collection(array, interp.gc_heap_mut(), child),
                        Some(2)
                    );
                    child.as_object().unwrap().offset()
                });
                Ok::<_, NativeError>(offset)
            })?;
            let before = scope.with_turn_parts(|interp, _| {
                interp.gc_heap_mut().set_gc_stress(1, true);
                interp.gc_heap_mut().gc_stats().clone()
            });
            for _ in 0..8 {
                scope.scope(|mut temporary| temporary.object().map(|_| ()))?;
            }
            scope.with_turn_parts(|interp, _| {
                let array = interp.escape_scoped(array).as_array().unwrap();
                let after = interp.gc_heap_mut().gc_stats().clone();
                let heap = interp.gc_heap();
                let child = array::get(array, heap, 1).as_object().unwrap();
                assert_ne!(child.offset(), old_child, "young child actually moved");
                assert_eq!(
                    crate::object::get(child, heap, "marker"),
                    Some(Value::number_i32(731))
                );
                assert!(after.minor_gc_cycles > before.minor_gc_cycles);
                assert!(after.minor_slot_updates > before.minor_slot_updates);
                check_cache(array, heap, DenseElementKind::Tagged);
                interp.gc_heap_mut().set_gc_stress(0, true);
            });
            Ok::<_, NativeError>(())
        })
    })
    .unwrap();
}

#[test]
fn reserved_writes_cover_gaps_and_publish_only_the_completed_range() {
    let mut heap = GcHeap::new().unwrap();
    let array =
        array::from_elements_old_for_fixture(&mut heap, (0..140).map(Value::number_i32)).unwrap();
    array::set_length(array, &mut heap, 2).unwrap();
    array::set_length(array, &mut heap, 68).unwrap();
    assert_eq!(
        array::push(array, &mut heap, Value::number_i32(9)).unwrap(),
        69
    );
    check_cache(array, &heap, DenseElementKind::HoleyInt32);
    heap.read_payload(array, |body| {
        elements::read_slab(&heap, body.slab, |slab| {
            for i in 2..68 {
                assert!(slab.get(i).unwrap().is_hole());
            }
        });
    });
    let mut values = [
        Value::number_i32(42),
        Value::number_f64(-0.0),
        Value::boolean(true),
    ];
    let array = array::write_dense_range(array, &mut heap, 67, &mut values).unwrap();
    check_cache(array, &heap, DenseElementKind::Tagged);
    assert_eq!(array::len(array, &heap), 70);
    for (i, value) in values.into_iter().enumerate() {
        assert_eq!(array::get(array, &heap, i + 67).to_bits(), value.to_bits());
    }
    assert!(array::get(array, &heap, 66).is_undefined());
}
