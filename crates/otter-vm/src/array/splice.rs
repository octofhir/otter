//! Prepared dense Array splice over the slab that owns its element words.
//!
//! # Contents
//! - Prove ordinary receiver state and the exact removed range in one read.
//! - Reuse a private fitting slab or build the replacement in final order.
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
    elements, record_slab_contents,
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

        if self.capacity < self.len.max(new_len) || elements::is_shared(self.slab) {
            return self.rebuild(heap, items, new_len, kind, removed, external_visit);
        }
        let new_kind = heap.with_payload(self.slab, |slab| {
            self.save_removed(slab, removed);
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
            body.dense_kind.set(new_kind as u8);
        });
        // Moving an existing edge never creates an unremembered parent:
        // move_within marks destination words dirty inside the slab. The heap
        // write re-grays the actual slab if concurrent marking visited it.
        if new_kind == DenseElementKind::Tagged {
            heap.record_bulk_writes(self.slab, items.iter().copied());
        }
        Ok(())
    }

    fn rebuild(
        &mut self,
        heap: &mut GcHeap,
        items: &mut [Value],
        new_len: usize,
        kind: DenseElementKind,
        removed: Option<&mut SmallVec<[Value; 8]>>,
        external_visit: &mut RootSlotVisitor<'_>,
    ) -> Result<(), OutOfMemory> {
        let required = self.len.max(new_len);
        let capacity = if required <= self.capacity {
            self.capacity
        } else {
            dense_growth_capacity(self.capacity, required)
        };
        let array_slot = std::ptr::addr_of_mut!(self.array).cast::<RawGc>();
        let mut visit = |visitor: &mut dyn FnMut(*mut RawGc)| {
            external_visit(visitor);
            visitor(array_slot);
            for item in items.iter_mut() {
                item.trace_value_slot_mut(visitor);
            }
        };
        let slab = elements::alloc_element_slab(
            heap,
            capacity,
            kind,
            SitePlacement::Young(0),
            &mut visit,
        )?;

        // The fresh slab is inaccessible to JavaScript and nothing can
        // collect before it is initialized and adopted. Re-read the old
        // slab from its owner after the allocation has forwarded it.
        heap.with_payload(self.array, |body| {
            let target = elements::body_of(slab).expect("fresh splice slab");
            // SAFETY: the unpublished fresh slab is distinct from the source.
            let target = unsafe { &mut *target };
            if let Some(source) = elements::body_of(body.slab) {
                // SAFETY: the array retains the old slab for this payload borrow.
                let source = unsafe { &*source };
                self.save_removed(source, removed);
                target.copy_range_from(source, 0..self.start, 0);
                target.copy_range_from(
                    source,
                    self.start + self.delete..self.len,
                    self.start + self.insert,
                );
            }
            target.set_range(self.start, items);
            target.set_len(new_len);
            body.adopt_slab(slab, new_len);
            body.set_length(new_len);
        });
        heap.record_write(self.array, &slab);
        record_slab_contents(heap, slab, new_len);
        Ok(())
    }

    fn save_removed(
        &self,
        slab: &elements::ElementSlabBody,
        removed: Option<&mut SmallVec<[Value; 8]>>,
    ) {
        if let Some(removed) = removed {
            removed.extend(
                (self.start..self.start + self.delete)
                    .map(|index| slab.get(index).expect("admitted live splice slot")),
            );
        }
    }
}
