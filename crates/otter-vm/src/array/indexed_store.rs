//! Admission and publication of computed dense array stores.
//!
//! # Contents
//! - [set_plain_dense_slot] classifies the receiver once and observes its original layout.
//! - [StoreMiss] separates a completed store, a protected reservation and guest semantics.
//! - [Replacement] detaches shared slabs only when a write can commit.
//!
//! # Invariants
//! Present own slots need only the dense guard. Holes, gaps and appends
//! require a plain shell and a proven prototype chain. No slab address
//! crosses a growth request. The driver publishes the PC before reservation
//! and the heap forwards both the receiver and the incoming value.
//!
//! # See also
//! [super::dense_push] publishes the initialized live prefix and its kind.

#![forbid(unsafe_code)]

use super::{ArrayBody, JsArray, dense_push, detach_elements, elements, reserve_dense_values};
use crate::Value;
use crate::element_feedback::StoreMiss;
use crate::heap_read::{CurrentMutation as _, CurrentPayload as _};
use otter_gc::{GcHeap, OutOfMemory};

/// A protected gap or append was admitted before publishing the frame.
/// No user code or mutation can intervene. Reservation forwards both words.
pub(crate) fn finish_dense_reservation(
    mut array: JsArray,
    heap: &mut GcHeap,
    index: usize,
    mut value: Value,
) -> Result<(), OutOfMemory> {
    let end = index + 1;
    reserve_dense_values(&mut array, heap, end, std::slice::from_mut(&mut value))?;
    dense_push::store_dense(heap, array, value, index, end);
    Ok(())
}

enum Write {
    Replace(Replacement),
    Append(dense_push::Append),
    Gap,
    Reserve,
}

/// Prepare and commit all noncollecting cases under one admission rule.
#[inline]
pub(crate) fn set_plain_dense_slot(
    arr: JsArray,
    heap: &mut GcHeap,
    index: usize,
    value: Value,
    no_inherited_indices: bool,
    feedback: Option<crate::feedback::InstructionFeedbackRecorder<'_>>,
) -> Result<(), StoreMiss<'static>> {
    let write = heap.read_payload(arr, |body| {
        let len = body.dense_len();
        let own = body.observe_dense_access(heap, feedback);
        if let Some(feedback) = feedback
            && index >= len
            && !feedback.element_out_of_bounds()
        {
            feedback.record_element_out_of_bounds();
        }
        let can_create = no_inherited_indices && body.exotic.is_null();
        if index < len {
            if !own || (!can_create && body.dense_value(heap, index).is_none_or(Value::is_hole)) {
                return None;
            }
            return Some(Write::Replace(Replacement::plan(body, index)));
        }
        if !can_create || body.beyond_dense_limit(index) {
            return None;
        }
        if index == len
            && let Some(tail) = dense_push::Append::plan(body)
        {
            return Some(Write::Append(tail));
        }
        Some(if index < body.dense_capacity() {
            Write::Gap
        } else {
            Write::Reserve
        })
    });
    match write {
        None => return Err(StoreMiss::Other),
        Some(Write::Replace(slot)) => {
            if slot.commit(arr, heap, index, value).is_err() {
                return Err(StoreMiss::Reserve(index));
            }
        }
        Some(Write::Append(tail)) => {
            if tail.commit(arr, heap, value).is_none() {
                return Err(StoreMiss::Reserve(index));
            }
        }
        Some(Write::Gap) => dense_push::store_dense(heap, arr, value, index, index + 1),
        Some(Write::Reserve) => return Err(StoreMiss::Reserve(index)),
    }
    Ok(())
}

/// A promise combinator owns a fixed array of pending holes. Settle only
/// the requested slot, leaving duplicate notifications and the rest of the
/// slab untouched.
pub(crate) fn fill_dense_hole(arr: JsArray, heap: &mut GcHeap, index: usize, value: Value) -> bool {
    let Some(slot) = heap.read_payload(arr, |body| {
        body.dense_value(heap, index)
            .is_some_and(Value::is_hole)
            .then(|| Replacement::plan(body, index))
    }) else {
        return false;
    };
    slot.commit(arr, heap, index, value)
        .expect("copying shared array elements");
    true
}

/// Only an admitted overwrite can detach a shared slab. Detachment and
/// installation cannot collect, so the shell's storage remains current.
struct Replacement {
    slab: elements::ElementSlabHandle,
    shared: bool,
    previous: u8,
}

impl Replacement {
    #[inline]
    fn plan(body: &ArrayBody, index: usize) -> Self {
        debug_assert!(index < body.dense_len() && index < body.length());
        Self {
            slab: body.slab,
            shared: body.shared_slab(),
            previous: body.dense_kind.get(),
        }
    }

    #[inline]
    fn commit(
        self,
        arr: JsArray,
        heap: &mut GcHeap,
        index: usize,
        value: Value,
    ) -> Result<(), otter_gc::OutOfMemory> {
        let Self {
            slab,
            shared,
            previous,
        } = self;
        let slab = if shared {
            detach_elements(arr, heap, slab)?
        } else {
            slab
        };
        let kind = heap.install_words(slab, value, index, |body, words, value, index| {
            elements::SlabMut::new(body, words).set(index, value)
        });
        // An overwrite never extends either length. Detachment has already
        // published its new slab handle. Only widening or repacking changes
        // the shell, and only the slab references the incoming value.
        if kind as u8 != previous {
            heap.edit_current(arr, kind, |body, kind| body.dense_kind.set(kind as u8));
        }
        Ok(())
    }
}
