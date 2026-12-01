//! Prepared dense Array splice over the slab that owns its element words.
//!
//! # Contents
//! - Prove ordinary receiver state and the exact removed range in one read.
//! - Reuse or extend a private slab, or initialize a replacement in final order.
//! - Preserve holes, write barriers and the optional removed values.
//!
//! # Invariants
//! Callers prove that writes have no indexed prototype effects. Splice
//! callers also prove the default species.
//! No allocation or JavaScript evaluation separates admission from commit.
//! Growth roots the source array and insertions before taking either slab's
//! address. In-place movement mutates the slab through its GC owner. A fresh
//! replacement is published only when all retained and inserted slots are ready.
//!
//! # See also
//! - `crate::array_prototype::splice_discard` owns argument coercion and realm guards.

use otter_gc::{GcHeap, OutOfMemory, SitePlacement, raw::RawGc};
use smallvec::SmallVec;

use super::{
    DenseElementKind, JsArray, RootSlotVisitor, Value, dense_growth_capacity, dense_kind_for_value,
    elements,
};

/// Bounds and storage of one observed ordinary Array splice.
pub(crate) struct DenseSplice {
    array: JsArray,
    slab: elements::ElementSlabHandle,
    len: usize,
    capacity: usize,
    kind: DenseElementKind,
    start: usize,
    delete: usize,
    insert: usize,
}

impl DenseSplice {
    pub(crate) fn result_len(&self) -> usize {
        self.len - self.delete + self.insert
    }

    /// The bounds closure sees the live logical length under the same read
    /// that establishes the array layout.
    pub(crate) fn prepare(
        array: JsArray,
        heap: &GcHeap,
        insert: usize,
        bounds: impl FnOnce(usize) -> Option<(usize, usize)>,
    ) -> Option<Self> {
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
            if delete != 0 {
                let slab = elements::body_of(body.slab)?;
                // SAFETY: the array keeps this slab live over the immutable read.
                if unsafe { (*slab).has_hole_in(start, end) } {
                    return None;
                }
            }
            Some(Self {
                array,
                slab: body.slab,
                len,
                capacity: body.dense_capacity(),
                kind: body.dense_kind(),
                start,
                delete,
                insert,
            })
        })
    }

    /// Complete the admitted splice. The caller keeps any external values
    /// needed after a collecting grow in its own roots.
    pub(crate) fn commit(
        mut self,
        heap: &mut GcHeap,
        items: &mut [Value],
        removed: Option<&mut SmallVec<[Value; 8]>>,
        external_visit: &mut RootSlotVisitor<'_>,
    ) -> Result<(), OutOfMemory> {
        assert_eq!(items.len(), self.insert, "prepared splice arity");
        if self.insert == 0 && self.delete == 0 {
            return Ok(());
        }
        let new_len = self.result_len();
        let kind = if self.kind == DenseElementKind::Tagged {
            self.kind
        } else {
            items
                .iter()
                .copied()
                .map(dense_kind_for_value)
                .fold(self.kind, DenseElementKind::join)
        };

        let required = self.len.max(new_len);
        let shared = elements::is_shared(self.slab);
        let mut extended = false;
        if self.capacity < required || shared {
            let capacity = if self.capacity < required {
                dense_growth_capacity(self.capacity, required)
            } else {
                self.capacity
            };
            if shared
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
            extended = true;
        }
        let new_kind = heap.with_payload(self.slab, |slab| {
            Self::save_removed(slab, self.start, self.delete, removed);
            slab.widen_for(kind);
            let tail = self.start + self.delete;
            if self.delete != self.insert {
                slab.move_within(tail, self.start + self.insert, self.len - tail);
            }
            slab.set_range(self.start, items);
            if new_len < self.len {
                slab.truncate(new_len);
            } else {
                slab.set_len(new_len);
            }
            slab.kind()
        });
        heap.with_payload(self.array, |body| {
            body.dense_len.set(new_len as u32);
            body.set_length(new_len);
            if extended {
                body.refresh_element_cache();
            } else {
                body.dense_kind.set(new_kind as u8);
            }
        });
        // Moving an existing edge never creates an unremembered parent:
        // move_within marks destination words dirty inside the slab. The heap
        // write re-grays the actual slab if concurrent marking visited it.
        if new_kind == DenseElementKind::Tagged {
            heap.record_bulk_writes(self.slab, items.iter().copied());
        }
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
        external_visit: &mut RootSlotVisitor<'_>,
    ) -> Result<(), OutOfMemory> {
        let array_slot = std::ptr::addr_of_mut!(self.array).cast::<RawGc>();
        let source_slot = std::ptr::addr_of_mut!(self.slab);
        let items = std::ptr::from_mut(items);
        let (start, delete) = (self.start, self.delete);
        let mut visit = |visitor: &mut dyn FnMut(*mut RawGc)| {
            external_visit(visitor);
            visitor(array_slot);
            visitor(source_slot.cast());
            // SAFETY: the caller's slice stays in place through the
            // allocation. The initializer reads it after this visit ends.
            for item in unsafe { &mut *items } {
                item.trace_value_slot_mut(visitor);
            }
        };
        // SAFETY: the visitor forwards the source and insertion values.
        // The initializer writes every live slot and the entire bitmap
        // before tracing the new cell or adopting it in the array.
        let slab = unsafe {
            elements::alloc_initialized_slab(
                heap,
                capacity,
                kind,
                SitePlacement::Young(0),
                &mut visit,
                |target| {
                    let source = elements::body_of(*source_slot).map(|body| &*body);
                    if let Some(source) = source {
                        Self::save_removed(source, start, delete, removed);
                    }
                    target.initialize_spliced(source, start, delete, &*items);
                },
            )
        }?;
        heap.with_payload(self.array, |body| {
            body.adopt_slab(slab);
            body.set_length(new_len);
        });
        heap.record_write(self.array, &slab);
        Ok(())
    }

    fn save_removed(
        slab: &elements::ElementSlabBody,
        start: usize,
        delete: usize,
        removed: Option<&mut SmallVec<[Value; 8]>>,
    ) {
        if let Some(removed) = removed {
            removed.extend(
                (start..start + delete)
                    .map(|index| slab.get(index).expect("admitted live splice slot")),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Interpreter, array};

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
                assert!(body.element_cache_is_current());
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
            heap.read_payload(current, |body| assert!(body.element_cache_is_current()));
        });
    }
}
