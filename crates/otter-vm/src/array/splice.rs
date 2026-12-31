//! Prepared dense Array splice over the slab that owns its element words.
//!
//! # Contents
//! - Prove ordinary receiver state and the exact removed range in one read.
//! - Reuse or extend a private slab, or initialize a replacement in final order.
//! - Size a private copy from the retained and inserted ranges.
//! - Preserve holes, write barriers and the optional removed values.
//!
//! # Invariants
//! Callers prove that writes have no indexed prototype effects. Splice
//! callers also prove the default species.
//! No JavaScript evaluation separates admission from commit. The heap epoch
//! is checked before any prepared array or slab offset can be accessed.
//! Growth roots the array, source slab and insertions before reservation.
//! In-place movement mutates the slab through its GC owner. A fresh
//! replacement is published only when all retained and inserted slots are ready.
//!
//! # See also
//! - `crate::array_prototype::splice_discard` owns argument coercion and realm guards.

#![forbid(unsafe_code)]

use crate::heap_read::CurrentPayload as _;
use crate::heap_read::{CurrentMutation as _, RootCurrent as _};
use otter_gc::{GcHeap, OutOfMemory, SitePlacement};
use smallvec::SmallVec;

use super::{
    DenseElementKind, JsArray, PendingRoots, Value, dense_growth_capacity, elements,
    initial_dense_kind,
};

/// Bounds and storage of one observed ordinary Array splice.
pub(crate) struct DenseSplice {
    operation: otter_gc::raw::Prepared<SpliceStorage>,
    result_len: usize,
}

struct SpliceStorage {
    array: JsArray,
    slab: elements::ElementSlabHandle,
    capacity: usize,
    shared: bool,
    kind: DenseElementKind,
    start: usize,
    delete: usize,
    insert: usize,
}

impl DenseSplice {
    pub(crate) fn result_len(&self) -> usize {
        self.result_len
    }

    /// The bounds closure sees the live logical length under the same read
    /// that establishes the array layout.
    pub(crate) fn prepare(
        array: JsArray,
        heap: &GcHeap,
        insert: usize,
        bounds: impl FnOnce(usize) -> Option<(usize, usize)>,
    ) -> Option<Self> {
        let mut result_len = 0;
        let operation = otter_gc::raw::Prepared::prepare(heap, |heap| {
            heap.read_payload(array, |body| {
                let len = body.length();
                if !body.exotic.is_null() || !body.expando.is_null() || body.dense_len() != len {
                    return None;
                }
                let (start, delete) = bounds(len)?;
                let end = start.checked_add(delete)?;
                if end > len {
                    return None;
                }
                let new_len = len.checked_sub(delete)?.checked_add(insert)?;
                let write_end = len.max(new_len);
                if start < write_end && write_end > super::MAX_DENSE_INDEX {
                    return None;
                }
                if delete != 0
                    && (body.slab.is_null()
                        || elements::read_slab(heap, body.slab, |slab| {
                            slab.has_hole_in(start, end)
                        }))
                {
                    return None;
                }
                result_len = new_len;
                Some(SpliceStorage {
                    array,
                    slab: body.slab,
                    capacity: body.dense_capacity(),
                    shared: body.shared_slab(),
                    kind: body.dense_kind(),
                    start,
                    delete,
                    insert,
                })
            })
        })?;
        Some(Self {
            operation,
            result_len,
        })
    }

    /// Complete the admitted splice. The caller keeps any external values
    /// needed after a collecting grow in its own roots.
    pub(crate) fn commit(
        self,
        heap: &mut GcHeap,
        items: &mut [Value],
        removed: Option<&mut SmallVec<[Value; 8]>>,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(), OutOfMemory> {
        self.operation
            .commit(heap, |heap, storage| {
                storage.apply(heap, self.result_len, items, removed, external_visit)
            })
            .expect("dense splice crossed a collection or changed heaps")
    }
}

impl SpliceStorage {
    fn apply(
        mut self,
        heap: &mut GcHeap,
        new_len: usize,
        items: &mut [Value],
        removed: Option<&mut SmallVec<[Value; 8]>>,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(), OutOfMemory> {
        assert_eq!(items.len(), self.insert, "prepared splice arity");
        if self.insert == 0 && self.delete == 0 {
            return Ok(());
        }

        let kind = if self.kind == DenseElementKind::Tagged || items.is_empty() {
            self.kind
        } else {
            self.kind.join(initial_dense_kind(items))
        };

        let mut extended = None;
        if self.capacity < new_len || self.shared {
            // A shared slab has zero writable capacity. Its replacement
            // never needs space for elements already removed by the splice.
            let capacity = dense_growth_capacity(self.capacity, new_len);
            if self.shared
                || self.kind != kind
                || !elements::try_extend_young_slab(heap, self.slab, capacity, kind)
            {
                return self.rebuild(
                    heap,
                    items,
                    capacity,
                    new_len,
                    kind,
                    removed,
                    external_visit,
                );
            }
            extended = Some(capacity as u32);
        }
        if self.delete != 0 && removed.is_some() {
            elements::read_slab(heap, self.slab, |slab| {
                slab.save_removed(self.start, self.delete, removed)
            });
        }
        let new_kind = heap.install_words(
            self.slab,
            &*items,
            (self.start, self.delete, kind),
            |body, words, items, (start, delete, kind)| {
                elements::SlabMut::new(body, words).splice(start, delete, items, kind)
            },
        );
        heap.edit_current(
            self.array,
            (new_len, extended, new_kind),
            |body, (new_len, extended, new_kind)| {
                body.dense_len.set(new_len as u32);
                body.set_length(new_len);
                if let Some(capacity) = extended {
                    body.dense_cap.set(capacity);
                }
                body.dense_kind.set(new_kind as u8);
            },
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn rebuild(
        &mut self,
        heap: &mut GcHeap,
        items: &mut [Value],
        capacity: usize,
        new_len: usize,
        kind: DenseElementKind,
        removed: Option<&mut SmallVec<[Value; 8]>>,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(), OutOfMemory> {
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let source = (!self.slab.is_null()).then(|| scope.local(self.slab, heap));
        let owner = scope.local(self.array, heap);
        let items = std::cell::RefCell::new(items);
        let slab = elements::alloc_initialized_slab(
            heap,
            capacity,
            kind,
            SitePlacement::Young(0),
            &mut |visitor| {
                external_visit(visitor);
                for item in items.borrow_mut().iter_mut() {
                    item.trace_body(visitor);
                }
            },
            elements::SlabInit::Splice {
                source,
                start: self.start,
                delete: self.delete,
                items: &items,
                removed,
            },
        )?;
        super::publish_replacement(heap, &owner, &scope.local(slab, heap), new_len);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Interpreter, array};
    use otter_gc::raw::LocalTransfer as _;

    #[test]
    fn shrinking_shared_splice_reserves_only_the_result_and_keeps_the_source() {
        let mut heap = GcHeap::new().unwrap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let mut original = [Value::number_i32(37); 512];
        original[0] = Value::hole();
        original[511] = Value::hole();
        let source = scope.local(
            elements::alloc_shared_slab(
                &mut heap,
                &original,
                DenseElementKind::HoleyInt32,
                &mut |_| {},
            )
            .unwrap(),
            &heap,
        );
        let slab = source.for_store(&heap);
        let owner = scope.local(
            array::from_shared_slab(&mut heap, slab, SitePlacement::Old, &mut |_| {}).unwrap(),
            &heap,
        );
        DenseSplice::prepare(owner.for_store(&heap), &heap, 1, |_| Some((1, 510)))
            .unwrap()
            .commit(&mut heap, &mut [Value::number_i32(11)], None, &mut |_| {})
            .unwrap();
        owner.read(&heap, |body| {
            assert!(!body.shared_slab());
            assert!(body.element_cache_is_current(&heap));
            assert_eq!(body.dense_capacity(), dense_growth_capacity(0, 3));
            assert_eq!(
                body.dense_values(&heap),
                [Value::hole(), Value::number_i32(11), Value::hole()]
            );
        });
        elements::read_slab(&heap, source.for_store(&heap), |slab| {
            assert!(slab.iter().eq(original));
        });
    }

    #[test]
    fn replacement_splice_transfers_opaque_holes_and_widens_packed_runs() {
        let mut heap = GcHeap::new().unwrap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        for (holey, double, widen) in [
            (true, false, false),
            (true, true, false),
            (false, false, true),
            (false, true, true),
        ] {
            let mut original: Vec<_> = (0..195)
                .map(|i| {
                    if holey && matches!(i, 0 | 62 | 65 | 127 | 128 | 194) {
                        Value::hole()
                    } else if double {
                        Value::number_f64(-f64::from(i) - 0.125)
                    } else {
                        Value::number_i32(i - 91)
                    }
                })
                .collect();
            let owner = scope.local(
                array::from_values_with_roots(
                    &mut heap,
                    &mut original,
                    SitePlacement::Old,
                    &mut |_| {},
                )
                .unwrap(),
                &heap,
            );
            let mut items = [Value::number_i32(71); 69];
            items[64] = match (widen, double) {
                (false, _) => Value::hole(),
                (true, false) => Value::number_f64(-0.0),
                (true, true) => Value::boolean(false),
            };
            let expected_removed: Vec<_> = original.splice(63..65, items).collect();
            let mut removed = SmallVec::new();
            heap.set_gc_stress(1, false);
            let cycles = heap.gc_cycle_counts();
            let operation =
                DenseSplice::prepare(owner.for_store(&heap), &heap, items.len(), |_| {
                    Some((63, 2))
                })
                .unwrap();
            operation
                .commit(&mut heap, &mut items, Some(&mut removed), &mut |_| {})
                .unwrap();
            assert_ne!(heap.gc_cycle_counts(), cycles);
            assert_eq!(removed.as_slice(), expected_removed.as_slice());
            owner.read(&heap, |body| {
                assert!(body.element_cache_is_current(&heap));
                body.with_dense(&heap, |slab| {
                    let slab = slab.unwrap();
                    assert!(
                        slab.iter()
                            .map(Value::to_bits)
                            .eq(original.iter().map(|v| v.to_bits()))
                    );
                    assert_eq!(
                        slab.present_indices().count(),
                        original.iter().filter(|v| !v.is_hole()).count()
                    );
                });
            });
        }
    }

    #[test]
    fn extending_the_last_slab_shifts_its_words_and_bitmap_in_place() {
        let mut vm = Interpreter::new().unwrap();
        vm.gc_heap_mut().set_gc_stress(0, false);
        vm.force_gc().unwrap();
        vm.with_handle_scope(|vm, scope| {
            let array = vm.scoped_array(scope, 0).unwrap();
            let last = vm.scoped_value(scope, Value::number_f64(-0.0));
            let element = vm.scoped_value(scope, Value::number_i32(71));
            vm.scoped_set_index(scope, array, 128, last).unwrap();
            vm.scoped_set_index(scope, array, 1, element).unwrap();
            let current = vm.escape_scoped(array).as_array().unwrap();
            let slab = vm.gc_heap().read_payload(current, |body| {
                assert_eq!(body.dense_capacity(), 129);
                body.slab
            });
            let mut items = [7, 8, 9].map(Value::number_i32);
            let mut removed = SmallVec::new();
            let plan =
                DenseSplice::prepare(current, vm.gc_heap(), items.len(), |_| Some((1, 1))).unwrap();
            plan.commit(
                vm.gc_heap_mut(),
                &mut items,
                Some(&mut removed),
                &mut |_| {},
            )
            .unwrap();

            let heap = vm.gc_heap();
            heap.read_payload(current, |body| {
                assert_eq!(body.slab, slab);
                assert!(body.dense_capacity() > 129);
                assert!(body.element_cache_is_current(heap));
                assert_eq!(body.dense_kind(), DenseElementKind::HoleyDouble);
            });
            assert_eq!(removed.as_slice(), &[Value::number_i32(71)]);
            assert_eq!(array::len(current, heap), 131);
            assert_eq!(array::get(current, heap, 3).as_i32(), Some(9));
            assert!(!array::has_own_element(current, heap, 4));
            assert!(!array::has_own_element(current, heap, 64));
            assert_eq!(
                array::get(current, heap, 130).as_f64().unwrap().to_bits(),
                (-0.0f64).to_bits()
            );
        });
    }

    #[test]
    fn rebuilding_a_splice_initializes_the_final_layout_after_evacuation() {
        let mut vm = Interpreter::new().unwrap();
        vm.gc_heap_mut().set_gc_stress(0, false);
        vm.with_handle_scope(|vm, scope| {
            let array = vm.scoped_array(scope, 0).unwrap();
            let last = vm.scoped_value(scope, Value::number_f64(-0.0));
            let replaced = vm.scoped_value(scope, Value::number_i32(71));
            vm.scoped_set_index(scope, array, 128, last).unwrap();
            vm.scoped_set_index(scope, array, 1, replaced).unwrap();
            vm.with_handle_scope(|vm, scope| {
                let child = vm.scoped_object_bare(scope).unwrap();
                let marker = vm.scoped_value(scope, Value::number_i32(733));
                vm.scoped_set(scope, child, "marker", marker).unwrap();
                let current = vm.escape_scoped(array).as_array().unwrap();
                let mut items = [vm.escape_scoped(child), Value::number_i32(42)];
                vm.gc_heap_mut().set_gc_stress(1, false);
                let cycles = vm.gc_heap().gc_cycle_counts();
                let plan =
                    DenseSplice::prepare(current, vm.gc_heap(), items.len(), |_| Some((1, 1)))
                        .unwrap();
                plan.commit(vm.gc_heap_mut(), &mut items, None, &mut |_| {})
                    .unwrap();
                assert_ne!(vm.gc_heap().gc_cycle_counts(), cycles);
            });
            vm.force_gc().unwrap();

            let current = vm.escape_scoped(array).as_array().unwrap();
            let heap = vm.gc_heap();
            assert_eq!(array::len(current, heap), 130);
            assert_eq!(array::get(current, heap, 2).as_i32(), Some(42));
            assert!(!array::has_own_element(current, heap, 3));
            assert!(!array::has_own_element(current, heap, 64));
            assert_eq!(
                array::get(current, heap, 129).as_f64().unwrap().to_bits(),
                (-0.0f64).to_bits()
            );
            let child = array::get(current, heap, 1).as_object().unwrap();
            assert_eq!(
                crate::object::get(child, heap, "marker").and_then(Value::as_i32),
                Some(733)
            );
            heap.read_payload(current, |body| assert!(body.element_cache_is_current(heap)));
        });
    }
}
