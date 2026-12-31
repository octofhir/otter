//! Indexed reads under a stable storage borrow.
//!
//! # Contents
//! Dense loads borrow the traced slab through the checked receiver. Typed loads
//! decode the current view and defer BigInt boxing to the published frame.
//!
//! # Invariants
//! A hit proves receiver identity even when a register changes. A dense hole
//! can become undefined only for a protected computed read. Iterator cursors
//! stop at logical length and hand absent properties back to the protocol.
//! Local typed extents end before mutation. Shared buffers lock per access.
//! Neither a managed edge nor a slice survives a collecting boundary.
//!
//! # See also
//! [crate::iterator_record] owns cursor encoding and observable steps.
//! [crate::binary::typed_array] owns byte geometry and numeric decoding.

#![forbid(unsafe_code)]

use super::{LoadMiss, record_non_array};
use crate::array::index_from_number;
use crate::binary::typed_array::TypedArrayBodyGc;
use crate::heap_read::CurrentPayload as _;
use crate::{Interpreter, Value, feedback::InstructionFeedbackRecorder};

#[inline(always)]
pub(crate) fn dense_load(
    slab: &crate::array::elements::SlabRead<'_>,
    key: Value,
    missing_is_undefined: bool,
    feedback: Option<InstructionFeedbackRecorder<'_>>,
) -> Result<Value, LoadMiss> {
    let index = key
        .as_number()
        .and_then(index_from_number)
        .ok_or(LoadMiss::Property)?;
    if let Some(value) = slab.get(index).filter(|v| !v.is_hole()) {
        return Ok(value);
    }
    if let Some(site) = feedback
        && !site.element_out_of_bounds()
    {
        site.record_element_out_of_bounds();
    }
    if missing_is_undefined {
        Ok(Value::UNDEFINED)
    } else {
        Err(LoadMiss::Property)
    }
}

impl Interpreter {
    #[inline(always)]
    pub(crate) fn probe_element_load(
        &self,
        feedback: Option<InstructionFeedbackRecorder<'_>>,
        receiver: Value,
        key: Value,
    ) -> Result<Value, LoadMiss> {
        let heap = &self.gc_heap;
        if let Some(array) = receiver.as_array() {
            return crate::array::ArrayBody::with_indexed_read(
                array,
                heap,
                feedback,
                |slab, plain| {
                    dense_load(
                        slab,
                        key,
                        plain && !self.array_index_accessor_protector,
                        feedback,
                    )
                },
            )
            .unwrap_or(Err(LoadMiss::Property));
        }
        self.load_non_array_element(feedback, receiver, key)
    }

    #[inline(never)]
    fn load_non_array_element(
        &self,
        feedback: Option<InstructionFeedbackRecorder<'_>>,
        receiver: Value,
        key: Value,
    ) -> Result<Value, LoadMiss> {
        let Some(handle) = receiver.as_typed_array_gc() else {
            return self.probe_other_load(feedback, receiver, key);
        };
        let heap = &self.gc_heap;
        let view = heap.read_payload(handle, TypedArrayBodyGc::indexed_view);
        record_non_array(feedback, receiver, Some(view.kind));
        let number = key.as_number().ok_or(LoadMiss::Property)?;
        let Some(index) = crate::property_dispatch::number_element_index(number) else {
            // Every numeric key is canonical on an integer-indexed exotic.
            // Fractions, negatives and NaN cannot reach the prototype.
            return Ok(Value::UNDEFINED);
        };
        if view.kind.is_bigint() {
            return Err(LoadMiss::BigInt(index));
        }
        let Some(bits) = view.read(heap, index) else {
            if let Some(feedback) = feedback
                && !feedback.element_out_of_bounds()
            {
                feedback.record_element_out_of_bounds();
            }
            return Ok(Value::UNDEFINED);
        };
        Ok(Value::number(
            view.kind.decode_number(bits).expect("numeric element kind"),
        ))
    }
}
