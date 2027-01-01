//! Indexed-element receiver feedback.
//!
//! # Contents
//! - Dense reads share storage only while the receiver and heap remain stable.
//! - Dense probes keep typed-view conversions outside the Array hit path.
//! - [LoadMiss] and [StoreMiss] retain no borrows of the heap across the publication boundary.
//! - Number element probes borrow a typed view once for its kind and extent.
//! - Recording one receiver family at a `LoadElement` / `StoreElement` site,
//!   or the array a fast iterator record steps at an `IteratorNext` site.
//! - Recording that an access at such a site named an index its receiver's
//!   dense elements do not hold: a store's append or gap, a load's hole or
//!   index past the elements of a plain Array.
//!
//! # Invariants
//! - A present own element requires the dense guard. Missing values need
//!   both a plain shell and an intact indexed prototype protector.
//! - Classification precedes the indexed operation, so getters, proxies, and
//!   throwing stores cannot leave a taken site looking unexecuted.
//! - One feedback-cell transition advances the owning function epoch exactly
//!   once; installed code keeps its own family guards and the next
//!   compilation reads the new family. Repeated observations are no-ops.
//! - Interpretation and compiled miss transitions pass the same site's
//!   recorder. A dense miss has no effect beyond the feedback observation.
//! - Typed probes never allocate. BigInt boxing and observable conversions
//!   wait until the caller publishes its frame and roots.
//!
//! # See also
//! - [`crate::call_feedback`] — the corresponding call-site publication rule.
//! - [`crate::binary::typed_array`] — checked element access.

use crate::array::index_from_number;
use crate::binary::typed_array::{TypedArrayBodyGc, TypedArrayKind};
use crate::executable::CodeBlockInstruction;
use crate::feedback::PropertyFeedbackSlot;
use crate::property_atom::AtomId;
use crate::property_ic::NamedStore;
mod reads;
use crate::heap_read::CurrentPayload as _;
use crate::jit::{JitElementFamily, JitElementRepr};
use crate::{Interpreter, Value, feedback::InstructionFeedbackRecorder};

/// The unfinished part of one computed read. No payload borrows the heap
/// or carries a moving value across publication of the source frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoadMiss {
    /// A known own unit with no shared body needs a one-unit string.
    Unit(u16),
    /// Flatten the receiver and read this in-bounds index.
    Flatten(u32),
    /// Load and box only after publication, using the current buffer extent.
    BigInt(usize),
    /// A bound key has already passed its identity guard in the register loop.
    Object(Option<crate::property_atom::AtomId>),
    /// General ToPropertyKey and receiver semantics.
    Property,
}

/// Work left after a noncollecting computed write. A reservation consumes
/// its index before reentry. A typed conversion must consult the current
/// extent *after* coercion, even when the old view was too short.
pub(crate) enum StoreMiss<'a> {
    Reserve(usize),
    ArrayName,
    Object {
        slot: Option<PropertyFeedbackSlot<'a>>,
        bound: Option<(AtomId, NamedStore<'a>)>,
    },
    Typed(Option<usize>),
    Other,
}

#[inline]
fn record_non_array(
    feedback: Option<InstructionFeedbackRecorder<'_>>,
    receiver: Value,
    kind: Option<TypedArrayKind>,
) {
    if let Some(feedback) = feedback {
        let family = if let Some(kind) = kind {
            if JitElementRepr::for_typed_kind(kind).is_some() {
                JitElementFamily::Typed(kind)
            } else {
                JitElementFamily::Generic
            }
        } else if receiver.is_string() {
            JitElementFamily::String
        } else {
            JitElementFamily::Generic
        };
        feedback.record_element_family(family);
    }
}

impl Interpreter {
    /// Observe the receiver before invoking any getter.
    #[inline(never)]
    fn probe_other_load(
        &self,
        feedback: Option<InstructionFeedbackRecorder<'_>>,
        receiver: Value,
        key: Value,
    ) -> Result<Value, LoadMiss> {
        record_non_array(feedback, receiver, None);
        if let Some(string) = receiver.as_string(&self.gc_heap) {
            let Some(index) = key
                .as_number()
                .and_then(index_from_number)
                .filter(|&index| index < string.len() as usize)
            else {
                if let Some(feedback) = feedback
                    && !feedback.element_out_of_bounds()
                {
                    feedback.record_element_out_of_bounds();
                }
                return Err(LoadMiss::Property);
            };
            let index = index as u32;
            let unit = string
                .contiguous_unit(index, &self.gc_heap)
                .ok_or(LoadMiss::Flatten(index))?;
            return crate::JsString::shared_unit_string(1, Some(unit), &self.gc_heap)
                .map(Value::string)
                .ok_or(LoadMiss::Unit(unit));
        }
        Err(if receiver.is_object() {
            LoadMiss::Object(None)
        } else {
            LoadMiss::Property
        })
    }

    /// Complete the noncollecting operation or return the exact next action.
    /// Only protected array writes can request a collecting reservation.
    #[inline(always)]
    pub(crate) fn probe_element_store<'a>(
        &mut self,
        instruction: Option<CodeBlockInstruction<'a>>,
        feedback: Option<InstructionFeedbackRecorder<'_>>,
        receiver: Value,
        key: Value,
        value: Value,
    ) -> Result<(), StoreMiss<'a>> {
        if let Some(array) = receiver.as_array() {
            let Some(index) = key.as_number().and_then(index_from_number) else {
                // A named property still supplies receiver feedback, but
                // cannot be evidence of an out-of-bounds indexed store.
                if let Some(feedback) = feedback {
                    feedback.record_element_family(crate::array::dense_element_family(
                        array,
                        &self.gc_heap,
                    ));
                }
                return Err(StoreMiss::ArrayName);
            };
            return crate::array::set_plain_dense_slot(
                array,
                &mut self.gc_heap,
                index,
                value,
                !self.array_index_accessor_protector,
                feedback,
            );
        }
        self.probe_non_array_store(instruction, feedback, receiver, key, value)
    }

    #[inline(never)]
    fn probe_non_array_store<'a>(
        &mut self,
        instruction: Option<CodeBlockInstruction<'a>>,
        feedback: Option<InstructionFeedbackRecorder<'_>>,
        receiver: Value,
        key: Value,
        value: Value,
    ) -> Result<(), StoreMiss<'a>> {
        let view = receiver.as_typed_array_gc().map(|handle| {
            self.gc_heap
                .read_payload(handle, TypedArrayBodyGc::indexed_view)
        });
        record_non_array(feedback, receiver, view.map(|v| v.kind));
        if let Some(view) = view {
            let number = key.as_number().ok_or(StoreMiss::Other)?;
            let index = crate::property_dispatch::number_element_index(number);
            let converted = if view.kind.is_bigint() {
                value.is_big_int()
            } else {
                value.is_number()
            };
            let Some(index) = index else {
                return if converted {
                    Ok(())
                } else {
                    Err(StoreMiss::Typed(None))
                };
            };
            if converted {
                let bits = view.kind.encode_bits(&self.gc_heap, &value);
                if !view.write(&mut self.gc_heap, index, bits)
                    && let Some(feedback) = feedback
                {
                    feedback.record_element_out_of_bounds();
                }
                return Ok(());
            }
            if let Some(feedback) = feedback
                && !feedback.element_out_of_bounds()
                && index >= view.length(&self.gc_heap)
            {
                feedback.record_element_out_of_bounds();
            }
            return Err(StoreMiss::Typed(Some(index)));
        }
        let object = receiver.as_object().ok_or(StoreMiss::Other)?;
        if let Some(feedback) = feedback {
            feedback.observe_keyed_receiver_width(|| {
                self.gc_heap.read_payload(object, |body| {
                    body.slot_count() >= crate::object::DEFAULT_INLINE_CAPACITY
                })
            });
        }
        // Keep the same slot through publication. Dense stores and typed
        // conversions never consult the ordinary object cache.
        let slot = instruction.and_then(CodeBlockInstruction::property_slot);
        let bound = if let Some(slot) = slot
            && let Some(atom) = slot.bound_atom(self, object, key)
        {
            match slot.native().probe_store(object, &mut self.gc_heap, value) {
                NamedStore::Complete => return Ok(()),
                pending => Some((atom, pending)),
            }
        } else {
            None
        };
        Err(StoreMiss::Object { slot, bound })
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
        let mut bounds = |site: &CodeBlock, receiver, key| {
            let feedback = site.feedback_recorder_at(0).unwrap();
            let before = feedback.element_out_of_bounds();
            if site.instr_at_index(0).unwrap().op == Op::LoadElement {
                let _ = interpreter.probe_element_load(Some(feedback), receiver, key);
            } else {
                assert!(
                    interpreter
                        .probe_element_store(
                            None,
                            Some(feedback),
                            receiver,
                            key,
                            Value::undefined()
                        )
                        .is_err()
                );
            }
            !before && feedback.element_out_of_bounds()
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
    fn non_index_array_probes_only_observe_the_receiver() {
        let mut vm = Interpreter::new().unwrap();
        let slab = crate::array::elements::alloc_shared_slab(
            &mut vm.gc_heap,
            &[Value::number_i32(17)],
            crate::array::DenseElementKind::PackedInt32,
            &mut |_| {},
        )
        .unwrap();
        let array = crate::array::from_shared_slab(
            &mut vm.gc_heap,
            slab,
            otter_gc::SitePlacement::Old,
            &mut |_| {},
        )
        .unwrap();
        let receiver = Value::array(array);
        let load = element_code_block();
        let store = element_site(Op::StoreElementStrict);
        for key in [
            Value::number_i32(-1),
            Value::double(-0.1),
            Value::double(0.25),
            Value::double(4294967295.0),
            Value::double(f64::NAN),
            Value::double(f64::NEG_INFINITY),
            Value::UNDEFINED,
        ] {
            assert_eq!(
                vm.probe_element_load(load.feedback_recorder_at(0), receiver, key),
                Err(LoadMiss::Property)
            );
            assert!(matches!(
                vm.probe_element_store(
                    None,
                    store.feedback_recorder_at(0),
                    receiver,
                    key,
                    Value::number_i32(88)
                ),
                Err(StoreMiss::ArrayName)
            ));
        }
        for site in [load, store] {
            let recorded = site.feedback_at(0).unwrap();
            assert_eq!(recorded.element_family(), JitElementFamily::DenseInt32);
            assert!(!recorded.element_out_of_bounds());
            assert_eq!(site.feedback_epoch(), 1);
        }
        assert!(crate::array::has_shared_elements(array, &vm.gc_heap));
        assert_eq!(
            vm.probe_element_load(None, receiver, Value::double(-0.0)),
            Ok(Value::number_i32(17))
        );
        assert_eq!(
            index_from_number(crate::number::NumberValue::Double(4294967294.0)),
            Some(4294967294)
        );
    }

    #[test]
    fn dense_probe_appends_only_at_a_protected_tail_and_records_pre_store_bounds() {
        use crate::array;
        let mut vm = Interpreter::new().unwrap();
        let array =
            array::from_elements_old_for_fixture(&mut vm.gc_heap, [Value::number_i32(1); 4])
                .unwrap();
        array::set_length(array, &mut vm.gc_heap, 3).unwrap();
        let receiver = Value::array(array);
        let key = Value::number_i32(3);
        let value = Value::double(2.5);
        let code = element_site(Op::StoreElementStrict);
        let feedback = code.feedback_recorder_at(0).unwrap();

        vm.array_index_accessor_protector = true;
        assert!(matches!(
            vm.probe_element_store(None, None, receiver, key, value),
            Err(StoreMiss::Other)
        ));
        vm.array_index_accessor_protector = false;
        assert!(matches!(
            vm.probe_element_store(None, None, receiver, Value::number_i32(4), value),
            Err(StoreMiss::Reserve(4))
        ));
        assert_eq!(array::len(array, &vm.gc_heap), 3);

        let before = vm.gc_heap.gc_cycle_counts();
        assert!(matches!(
            vm.probe_element_store(None, Some(feedback), receiver, key, value),
            Ok(())
        ));
        assert_eq!(vm.gc_heap.gc_cycle_counts(), before);
        assert_eq!(array::len(array, &vm.gc_heap), 4);
        assert_eq!(vm.probe_element_load(None, receiver, key), Ok(value));
        assert!(feedback.element_out_of_bounds());
        assert_eq!(
            code.feedback_at(0).unwrap().element_family(),
            JitElementFamily::DenseInt32
        );
        assert_eq!(
            array::dense_element_family(array, &vm.gc_heap),
            JitElementFamily::DenseFloat64
        );
    }

    #[test]
    fn only_growth_requests_reservation_before_a_gap_store() {
        use crate::array;
        let mut vm = Interpreter::new().unwrap();
        let array = array::alloc_array_old_for_fixture(&mut vm.gc_heap).unwrap();
        vm.with_handle_scope(|vm, scope| {
            let root = vm.scoped_value(scope, Value::array(array));
            for index in [2, 6] {
                let receiver = vm.escape_scoped(root);
                let key = Value::number_i32(index);
                let value = Value::number_i32(index + 20);
                let probe = vm.probe_element_store(None, None, receiver, key, value);
                assert!(matches!(
                    (&probe, index),
                    (Err(StoreMiss::Reserve(2)), 2) | (Ok(()), 6)
                ));
                if let Err(StoreMiss::Reserve(index)) = probe {
                    array::finish_dense_reservation(
                        receiver.as_array().unwrap(),
                        &mut vm.gc_heap,
                        index,
                        value,
                    )
                    .unwrap();
                }
                let array = vm.escape_scoped(root).as_array().unwrap();
                assert_eq!(array::len(array, &vm.gc_heap), index as usize + 1);
                assert_eq!(array::get(array, &vm.gc_heap, index as usize), value);
                assert!(!array::has_own_element(
                    array,
                    &vm.gc_heap,
                    index as usize - 1
                ));
            }
        });
    }

    #[test]
    fn dense_probe_republishes_packed_kind_after_filling_the_last_hole() {
        use crate::array;
        let mut vm = Interpreter::new().unwrap();
        let array = array::from_elements_old_for_fixture(
            &mut vm.gc_heap,
            [Value::number_i32(1), Value::hole()],
        )
        .unwrap();
        assert!(matches!(
            vm.probe_element_store(
                None,
                None,
                Value::array(array),
                Value::number_i32(1),
                Value::double(2.5)
            ),
            Ok(())
        ));
        assert_eq!(
            array::dense_element_family(array, &vm.gc_heap),
            JitElementFamily::DenseFloat64
        );
    }

    #[test]
    fn dense_probe_detaches_only_on_commit_and_records_the_original_family() {
        use crate::array;
        let mut vm = Interpreter::new().unwrap();
        let slab = array::elements::alloc_shared_slab(
            &mut vm.gc_heap,
            &[Value::number_i32(9)],
            array::DenseElementKind::PackedInt32,
            &mut |_| {},
        )
        .unwrap();
        let array = array::from_shared_slab(
            &mut vm.gc_heap,
            slab,
            otter_gc::SitePlacement::Old,
            &mut |_| {},
        )
        .unwrap();
        let receiver = Value::array(array);
        let code = element_site(Op::StoreElementStrict);
        let feedback = code.feedback_recorder_at(0).unwrap();
        let value = Value::double(2.5);

        assert!(matches!(
            vm.probe_element_store(None, Some(feedback), receiver, Value::number_i32(1), value),
            Err(StoreMiss::Reserve(1))
        ));
        assert!(feedback.element_out_of_bounds());
        assert!(array::has_shared_elements(array, &vm.gc_heap));
        assert_eq!(
            vm.probe_element_load(None, receiver, Value::double(-0.0)),
            Ok(Value::number_i32(9))
        );
        assert!(matches!(
            vm.probe_element_store(None, Some(feedback), receiver, Value::double(-0.0), value),
            Ok(())
        ));
        assert!(!array::has_shared_elements(array, &vm.gc_heap));
        assert_eq!(
            code.feedback_at(0).unwrap().element_family(),
            JitElementFamily::DenseInt32
        );
        assert_eq!(
            crate::array::dense_element_family(array, &vm.gc_heap),
            JitElementFamily::DenseFloat64
        );
        assert_eq!(
            vm.probe_element_load(None, receiver, Value::number_i32(0)),
            Ok(value)
        );
    }

    #[test]
    fn numeric_view_probes_check_live_extent_and_decline_observable_coercions() {
        use crate::binary::{JsArrayBuffer, JsTypedArray, TypedArrayKind};
        let mut vm = Interpreter::new().unwrap();
        let buffer = JsArrayBuffer::new_resizable_with_roots(12, 16, &mut vm.gc_heap, &mut |_| {})
            .unwrap()
            .unwrap();
        let view =
            JsTypedArray::new(&mut vm.gc_heap, buffer, TypedArrayKind::Uint32, 4, 2).unwrap();
        let receiver = Value::typed_array(view);
        let site = element_site(Op::StoreElementStrict);
        let feedback = site.feedback_recorder_at(0).unwrap();
        let zero = Value::double(-0.0);
        let value = Value::double(4_294_967_303.0);
        assert!(matches!(
            vm.probe_element_store(None, Some(feedback), receiver, zero, value),
            Ok(())
        ));
        assert_eq!(
            site.feedback_at(0).unwrap().element_family(),
            JitElementFamily::Typed(TypedArrayKind::Uint32)
        );
        assert!(!feedback.element_out_of_bounds());
        assert_eq!(
            vm.probe_element_load(None, receiver, zero),
            Ok(view.get(&mut vm.gc_heap, 0).unwrap())
        );
        assert!(buffer.resize(&mut vm.gc_heap, 8));
        assert_eq!(
            vm.probe_element_load(None, receiver, zero),
            Ok(Value::undefined())
        );
        assert!(matches!(
            vm.probe_element_store(None, Some(feedback), receiver, zero, receiver),
            Err(StoreMiss::Typed(Some(0)))
        ));
        assert!(feedback.element_out_of_bounds());
        let epoch = site.feedback_epoch();
        assert!(matches!(
            vm.probe_element_store(None, Some(feedback), receiver, zero, Value::number_i32(42)),
            Ok(())
        ));
        assert_eq!(site.feedback_epoch(), epoch);
        assert!(buffer.resize(&mut vm.gc_heap, 12));
        assert_eq!(
            vm.probe_element_load(None, receiver, zero)
                .unwrap()
                .as_number()
                .unwrap()
                .as_f64(),
            7.0
        );
        buffer.detach(&mut vm.gc_heap);
        assert!(matches!(
            vm.probe_element_store(None, None, receiver, zero, value),
            Ok(())
        ));
        assert_eq!(
            vm.probe_element_load(None, receiver, zero),
            Ok(Value::undefined())
        );
    }

    #[test]
    fn bigint_views_reach_the_collecting_boxer_and_throwing_converter() {
        use crate::binary::{JsArrayBuffer, JsTypedArray, TypedArrayKind};
        let mut vm = Interpreter::new().unwrap();
        let buffer = JsArrayBuffer::new(&mut vm.gc_heap, 8).unwrap();
        let view =
            JsTypedArray::new(&mut vm.gc_heap, buffer, TypedArrayKind::BigInt64, 0, 1).unwrap();
        let receiver = Value::typed_array(view);
        let zero = Value::number_i32(0);
        assert_eq!(
            vm.probe_element_load(None, receiver, zero),
            Err(LoadMiss::BigInt(0))
        );
        assert!(matches!(
            vm.probe_element_store(None, None, receiver, zero, zero),
            Err(StoreMiss::Typed(Some(0)))
        ));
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
