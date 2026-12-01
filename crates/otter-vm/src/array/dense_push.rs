//! Dense append publication and noncollecting ordinary-array push.
//!
//! # Contents
//! - One slab append owner for reserved dense writes, including hole filling.
//! - A guarded append that can extend the current young slab in place.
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
    ArrayBody, JsArray, MAX_DENSE_INDEX, dense_growth_capacity, dense_kind_for_value, elements,
    record_array_write,
};
use crate::Value;
use otter_gc::GcHeap;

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

#[cfg(test)]
mod tests;
