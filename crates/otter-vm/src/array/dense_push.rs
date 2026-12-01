//! Dense append publication and noncollecting ordinary-array push.
//!
//! # Contents
//! - One slab append owner for reserved dense writes, including hole filling.
//! - A guarded append that can extend the current young slab in place.
//! - Bulk append of immediate UTF-16 code units with one rooted reservation.
//!
//! # Invariants
//! - The initialized slab prefix is published before the body's cached length.
//! - A leaf append never moves the slab. In-place growth republishes its
//!   capacity before the append publishes the initialized slot.
//! - A leaf miss has no effects. A hit records both array and slab write barriers.
//! - Callers prove the source-realm indexed-prototype protector before the leaf.
//!
//! # See also
//! - [`super::elements`] owns representation widening and dirty slot ranges.
//! - [`crate::runtime_stubs::array_push_leaf`] owns the compiled result boundary.

use super::{
    ArrayBody, DenseElementKind, JsArray, MAX_DENSE_INDEX, dense_growth_capacity,
    dense_kind_for_value, elements, record_array_write, reserve_dense_capacity,
};
use crate::Value;
use otter_gc::{GcHeap, OutOfMemory, heap::RootSlotVisitor};

impl ArrayBody {
    /// Append to already reserved storage without allocating or collecting.
    #[inline]
    pub(super) fn push_dense(&mut self, value: Value) {
        let len = self.dense_len();
        assert!(
            len < self.dense_capacity(),
            "dense push without a reservation"
        );
        let slab = self.slab_body_mut().expect("dense push without a slab");
        slab.set(len, value);
        slab.set_len(len + 1);
        let kind = slab.kind();
        self.dense_len.set((len + 1) as u32);
        self.dense_kind.set(kind as u8);
    }
}

/// Complete a plain tail append, or decline before any mutation.
///
/// No sidecar means extensible, writable length, default prototype ownership,
/// and no indexed descriptors, accessors, sparse elements, or captured JSON.
/// The named expando cannot affect indexed writes after callable resolution.
pub(crate) fn try_push_without_collection(
    arr: JsArray,
    heap: &mut GcHeap,
    value: Value,
) -> Option<usize> {
    let (len, full) = heap.with_payload(arr, |body| {
        let len = body.length();
        if !body.exotic.is_null() || len != body.dense_len() || len >= MAX_DENSE_INDEX {
            return None;
        }
        if len >= body.dense_capacity() {
            if body.dense_capacity() != len || len == 0 {
                return None;
            }
            return Some((len, Some((body.slab, body.dense_kind()))));
        }
        body.push_dense(value);
        body.set_length(len + 1);
        Some((len, None))
    })?;
    if let Some((slab, kind)) = full {
        if kind.join(dense_kind_for_value(value)) != kind
            || !elements::try_extend_young_slab(
                heap,
                slab,
                dense_growth_capacity(len, len + 1),
                kind,
            )
        {
            return None;
        }
        heap.with_payload(arr, |body| {
            body.refresh_element_cache();
            body.push_dense(value);
            body.set_length(len + 1);
        });
    }
    record_array_write(heap, arr, &value);
    Some(len + 1)
}

/// Append immediate integers to an ordinary Array with a complete dense tail.
/// The source buffer owns its units across any moving collection. An empty
/// Array reserves at least this span and new capacity adopts packed Int32.
pub(crate) fn append_code_units(
    mut arr: JsArray,
    heap: &mut GcHeap,
    units: &[u16],
    roots: &mut RootSlotVisitor<'_>,
) -> Option<Result<(), OutOfMemory>> {
    let start = heap.read_payload(arr, |body| {
        let len = body.length();
        (body.exotic.is_null() && len == body.dense_len()).then_some(len)
    })?;
    let target = start.checked_add(units.len())?;
    if target > MAX_DENSE_INDEX {
        return None;
    }
    let result =
        reserve_dense_capacity(&mut arr, heap, target, DenseElementKind::PackedInt32, roots);
    if let Err(error) = result {
        return Some(Err(error));
    }
    heap.with_payload(arr, |body| {
        let slab = body.slab_body_mut().expect("reserved code unit storage");
        slab.append_code_units(units);
        body.dense_len.set(target as u32);
        body.set_length(target);
    });
    Some(Ok(()))
}

#[cfg(test)]
mod tests;
