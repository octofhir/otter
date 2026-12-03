//! Indexed-element receiver feedback.
//!
//! # Contents
//! - Recording one receiver family at a `LoadElement` / `StoreElement` site,
//!   or the array a fast iterator record steps at an `IteratorNext` site.
//! - Recording that an access at such a site named an index its receiver's
//!   dense elements do not hold: a store's append or gap, a load's hole or
//!   index past the elements of a plain Array.
//!
//! # Invariants
//! - Classification precedes the indexed operation, so getters, proxies, and
//!   throwing stores cannot leave a taken site looking unexecuted.
//! - One feedback-cell transition advances the owning function epoch exactly
//!   once; installed code keeps its own family guards and the next
//!   compilation reads the new family. Repeated observations are no-ops.
//! - Interpretation and compiled miss transitions pass the same site's
//!   recorder; bounds probes stop when that cell has seen an absent index.
//!
//! # See also
//! - [`crate::call_feedback`] — the corresponding call-site publication rule.
//! - [`crate::property_dispatch::elements`] — receiver classification.

use crate::{Interpreter, Value, feedback::InstructionFeedbackRecorder};
use otter_bytecode::Op;

impl Interpreter {
    /// Record one computed access before it can coerce, throw or invoke JS.
    pub(crate) fn record_element_access_feedback(
        &self,
        feedback: InstructionFeedbackRecorder<'_>,
        op: Op,
        receiver: Value,
        key: Value,
    ) {
        if !matches!(
            op,
            Op::LoadElement | Op::StoreElement | Op::StoreElementStrict
        ) {
            return;
        }
        feedback.record_element_family(self.element_family_of(receiver));
        if matches!(op, Op::StoreElement | Op::StoreElementStrict)
            && let Some(object) = receiver.as_object()
        {
            feedback.observe_keyed_receiver_width(|| {
                self.gc_heap.read_payload(object, |body| {
                    body.slot_count() >= crate::object::DEFAULT_INLINE_CAPACITY
                })
            });
        }
        self.record_element_bounds_feedback(feedback, op, receiver, key);
    }

    fn record_element_bounds_feedback(
        &self,
        feedback: InstructionFeedbackRecorder<'_>,
        op: Op,
        receiver: Value,
        key: Value,
    ) -> bool {
        if feedback.element_out_of_bounds() {
            return false;
        }
        let absent = match op {
            Op::StoreElement | Op::StoreElementStrict => {
                self.element_index_out_of_bounds(receiver, key)
            }
            Op::LoadElement => {
                if let Some(string) = receiver.as_string(&self.gc_heap) {
                    key.as_number()
                        .and_then(crate::array::index_from_number)
                        .is_none_or(|index| index >= string.len() as usize)
                } else {
                    self.plain_array_index_absent(receiver, key)
                }
            }
            _ => false,
        };
        absent && feedback.record_element_out_of_bounds()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CodeBlock, jit::JitElementFamily};
    use otter_bytecode::{Op, Operand};

    fn element_code_block() -> std::sync::Arc<CodeBlock> {
        element_site(Op::LoadElement)
    }

    fn element_site(op: Op) -> std::sync::Arc<CodeBlock> {
        CodeBlock::jit_test_stub(
            42,
            3,
            0,
            &[crate::jit::JitTestInstruction::new(
                op,
                0,
                0,
                vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::Register(2),
                ],
            )],
            &[],
        )
    }

    #[test]
    fn an_access_past_the_dense_elements_marks_its_site_once() {
        let mut interpreter = Interpreter::new().expect("fixture interpreter bootstrap");
        let array = crate::array::alloc_array_old_for_fixture(&mut interpreter.gc_heap)
            .expect("fixture array");
        let receiver = Value::array(array);
        let store = element_site(Op::StoreElement);
        let bounds = |site: &CodeBlock, receiver, key| {
            interpreter.record_element_bounds_feedback(
                site.feedback_recorder_at(0).unwrap(),
                site.instr_at_index(0).unwrap().op,
                receiver,
                key,
            )
        };
        // Index 0 of an empty Array is an append.
        assert!(bounds(&store, receiver, Value::number_i32(0)));
        assert_eq!(store.feedback_epoch(), 1);
        assert!(!bounds(&store, receiver, Value::number_i32(3)));
        assert_eq!(store.feedback_epoch(), 1);
        assert!(store.feedback_at(0).unwrap().element_out_of_bounds());

        // A computed Number key need not carry an Int32 tag. The same
        // append/gap observation must survive pure Double boxing.
        for key in [
            Value::double(0.0),
            Value::double(-0.0),
            Value::double(3.0),
            Value::double(2_147_483_648.0),
        ] {
            let site = element_site(Op::StoreElement);
            assert!(bounds(&site, receiver, key));
            assert_eq!(site.feedback_epoch(), 1);
            assert!(!bounds(&site, receiver, key));
            assert_eq!(site.feedback_epoch(), 1);
        }

        // A load past a plain Array's elements marks its site once; a
        // negative key is a name, not an absent index.
        let load = element_site(Op::LoadElement);
        assert!(!bounds(&load, receiver, Value::number_i32(-1)));
        assert!(bounds(&load, receiver, Value::number_i32(5)));
        assert!(!bounds(&load, receiver, Value::number_i32(6)));
        assert!(load.feedback_at(0).unwrap().element_out_of_bounds());

        // Negative and non-int keys, and non-element receivers are not
        // element-bounds questions.
        let other = element_site(Op::StoreElement);
        for (receiver, key) in [
            (receiver, Value::number_i32(-1)),
            (receiver, Value::number_f64(0.5)),
            (receiver, Value::double(f64::NAN)),
            (receiver, Value::double(f64::INFINITY)),
            (receiver, Value::double(4_294_967_295.0)),
            (Value::UNDEFINED, Value::number_i32(0)),
        ] {
            assert!(!bounds(&other, receiver, key));
        }
        assert!(!other.feedback_at(0).unwrap().element_out_of_bounds());
    }

    #[test]
    fn material_family_transition_advances_epoch_once() {
        let code_block = element_code_block();
        let feedback = code_block.feedback_recorder_at(0).unwrap();
        assert!(feedback.record_element_family(JitElementFamily::DenseFloat64));
        assert_eq!(code_block.feedback_epoch(), 1);
        assert!(!feedback.record_element_family(JitElementFamily::DenseFloat64));
        assert_eq!(code_block.feedback_epoch(), 1);

        // `Unseen` represents Empty/HoleyDouble. It is transient before a
        // site specializes, but generalizes an already-packed access.
        assert!(feedback.record_element_family(JitElementFamily::Unseen));
        assert_eq!(code_block.feedback_epoch(), 2);
        assert_eq!(
            code_block.feedback_at(0).unwrap().element_family(),
            JitElementFamily::Generic,
        );
        assert!(!feedback.record_element_family(JitElementFamily::DenseTagged));
        assert_eq!(code_block.feedback_epoch(), 2);
    }
}
