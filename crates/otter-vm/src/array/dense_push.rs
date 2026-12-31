//! Dense append publication and noncollecting ordinary-array push.
//!
//! # Contents
//! - One slab append owner for reserved dense writes, including hole filling.
//! - Repeated fills and tagged slices share one barrier and one publication.
//! - A guarded append shared by indexed stores and push that can extend
//!   the current young slab in place.
//! - Bulk append of immediate UTF-16 code units with one rooted reservation.
//!
//! # Invariants
//! - The initialized slab prefix is published before the body's cached length.
//! - A leaf append never moves the slab. In-place growth republishes its
//!   capacity and the initialized prefix in the same shell update.
//! - A leaf miss has no effects. The slab owns the incoming edges on a hit.
//!   Updating the array's lengths, kind and capacity creates no new edge.
//! - Callers prove the source-realm indexed-prototype protector before the leaf.
//!
//! # See also
//! - [`super::elements`] owns representation widening and dirty slot ranges.
//! - [`crate::runtime_stubs::array_push_leaf`] owns the compiled result boundary.

use super::{
    DenseElementKind, JsArray, MAX_DENSE_INDEX, dense_growth_capacity, dense_kind_for_value,
    elements, reserve_dense_capacity,
};
use crate::Value;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use otter_gc::{GcHeap, OutOfMemory, heap::PendingRoots};

/// Both a repeated value and a borrowed range report their incoming edges
/// once on the slab, independent of the length of a repeated fill.
pub(super) trait DenseInput: otter_gc::GcStore + Copy {
    fn write(self, slab: &mut elements::SlabMut<'_>, start: usize, end: usize);
}
impl DenseInput for Value {
    #[inline]
    fn write(self, slab: &mut elements::SlabMut<'_>, start: usize, end: usize) {
        if end - start != 1 {
            slab.fill(start, end, self);
        } else if start == slab.len() {
            slab.append(start, self);
        } else {
            slab.set(start, self);
        }
    }
}
impl DenseInput for &[Value] {
    #[inline]
    fn write(self, slab: &mut elements::SlabMut<'_>, start: usize, end: usize) {
        assert_eq!(end - start, self.len());
        slab.write_values(start, self);
    }
}

/// Fill gaps and install a reserved range under the slab's write pin.
/// Publish its final layout on the shell once, after releasing that pin.
#[inline]
pub(super) fn store_dense<V: DenseInput>(
    heap: &mut GcHeap,
    arr: JsArray,
    value: V,
    start: usize,
    end: usize,
) {
    let owner = heap.read_payload(arr, |body| body.slab);
    let (len, kind, capacity) = heap.install_words(
        owner,
        value,
        (start, end),
        |body, words, values, (start, end)| {
            let mut slab = elements::SlabMut::new(body, words);
            let len = slab.len();
            if len < start {
                slab.append_holes(start);
            }
            values.write(&mut slab, start, end);
            (slab.len() as u32, slab.kind(), slab.capacity() as u32)
        },
    );
    heap.edit_current(arr, (len, kind, capacity), |body, (len, kind, capacity)| {
        body.dense_len.set(len);
        body.dense_kind.set(kind as u8);
        body.dense_cap.set(capacity);
        body.set_length(body.length().max(len as usize));
        body.dense_own_guard.set(body.guard_for_storage(false));
    });
}

/// Complete a plain tail append, or decline before any mutation.
///
/// No sidecar means extensible, writable length, default prototype ownership,
/// and no indexed descriptors, accessors, or sparse elements.
/// The named expando cannot affect indexed writes after callable resolution.
#[inline]
pub(crate) fn try_push_without_collection(
    arr: JsArray,
    heap: &mut GcHeap,
    value: Value,
) -> Option<usize> {
    heap.read_payload(arr, Append::plan)?
        .commit(arr, heap, value)
}

/// The indexed store has already pinned the shell for bounds feedback.
/// Keep the checked target only until the immediate noncollecting commit.
pub(super) struct Append {
    len: usize,
    slab: elements::ElementSlabHandle,
    kind: DenseElementKind,
    full: bool,
}

impl Append {
    #[inline]
    pub(super) fn plan(body: &super::ArrayBody) -> Option<Self> {
        let len = body.length();
        if !body.exotic.is_null()
            || len != body.dense_len()
            || len >= MAX_DENSE_INDEX
            || body.slab.is_null()
            || body.shared_slab()
            || len > body.dense_capacity()
        {
            return None;
        }
        Some(Self {
            len,
            slab: body.slab,
            kind: body.dense_kind(),
            full: len == body.dense_capacity(),
        })
    }

    #[inline]
    pub(super) fn commit(self, arr: JsArray, heap: &mut GcHeap, value: Value) -> Option<usize> {
        let Self {
            len,
            slab,
            kind,
            full,
        } = self;
        if full
            && (len == 0
                || kind.join(dense_kind_for_value(value)) != kind
                || !elements::try_extend_young_slab(
                    heap,
                    slab,
                    dense_growth_capacity(len, len + 1),
                    kind,
                ))
        {
            return None;
        }
        let (kind, capacity) = heap.install_words(slab, value, len, |body, words, value, len| {
            let mut slab = elements::SlabMut::new(body, words);
            (slab.append(len, value) as u8, slab.capacity() as u32)
        });
        // No allocation or shared-slab copy can change the base or guard.
        // The completed append already knows the final kind and capacity.
        heap.edit_current(
            arr,
            (len + 1, kind, capacity),
            |body, (len, kind, capacity)| {
                body.dense_len.set(len as u32);
                body.set_length(len);
                body.dense_kind.set(kind);
                body.dense_cap.set(capacity);
            },
        );
        Some(len + 1)
    }
}

/// Append immediate integers to an ordinary Array with a complete dense tail.
/// The source buffer owns its units across any moving collection. An empty
/// Array reserves at least this span and new capacity adopts packed Int32.
pub(crate) fn append_code_units(
    mut arr: JsArray,
    heap: &mut GcHeap,
    units: &[u16],
    roots: &mut PendingRoots<'_>,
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
    if !units.is_empty() {
        let slab = heap.read_payload(arr, |body| body.slab);
        heap.install_words(slab, (), units, |body, words, (), units| {
            elements::SlabMut::new(body, words).append_code_units(units);
        });
        heap.edit_current(arr, target, |body, target| {
            body.dense_len.set(target as u32);
            body.set_length(target);
        });
    }
    Some(Ok(()))
}

#[cfg(test)]
mod tests;
