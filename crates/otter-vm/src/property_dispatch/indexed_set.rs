//! Probe a computed assignment and finish its miss after publication.
//!
//! # Contents
//! - [StoreSite] ties strictness and optional local handlers to the source.
//! - [IndexedSet] carries copies of the three inputs, never a frame borrow.
//! - [StoreSite::probe_miss] handles a classified element miss without retrying the receiver.
//! - [Interpreter::finish_indexed_set] consumes one classified miss.
//!
//! # Invariants
//! The probe has already recorded the receiver. Reservations commit before
//! any reentry. Numeric view stores convert once before using live bounds.
//! An ordinary property miss leaves current operands for one observable Set.
//! Bound stores retain only the stable atom and pending handler position.
//! No register or native activation borrow survives guest execution.
//!
//! # See also
//! [crate::element_feedback] for classification and [super::keyed] for
//! non-observable object writes.

#![forbid(unsafe_code)]

use super::StoreAction;
use crate::activation_stack::ActivationStack;
use crate::element_feedback::StoreMiss;
use crate::executable::CodeBlockInstruction;
use crate::feedback::{InstructionFeedbackRecorder, PropertyFeedbackSlot};
use crate::native_abi::CommittedValueError;
use crate::property_atom::AtomId;
use crate::property_ic::{NamedStore, PropertyIcKind};
use crate::{CodeBlock, ExecutionContext, Interpreter, Value, VmPropertyKey, array, object};
use otter_bytecode::Op;

pub(crate) struct IndexedSet {
    pub(crate) receiver: Value,
    pub(crate) key: Value,
    pub(crate) value: Value,
}

pub(crate) enum SetMiss<'a> {
    Element(StoreMiss),
    Bound(AtomId, NamedStore<'a>),
}

pub(crate) struct StoreSite<'a> {
    source: Option<(&'a CodeBlock, usize)>,
    strict: bool,
}

impl<'a> StoreSite<'a> {
    pub(crate) fn at(function: &'a CodeBlock, instr: CodeBlockInstruction<'_>) -> Self {
        Self {
            source: Some((function, instr.instruction_pc as usize)),
            strict: function.is_strict || instr.op == Op::StoreElementStrict,
        }
    }

    pub(super) fn unbound(strict: bool) -> Self {
        Self {
            source: None,
            strict,
        }
    }

    /// Trial writes never collect. Interpreter frames and generated-code
    /// misses use the same probe and finish any remaining effect once.
    #[inline]
    pub(crate) fn probe(
        &self,
        vm: &mut Interpreter,
        feedback: Option<InstructionFeedbackRecorder<'_>>,
        inputs: &IndexedSet,
    ) -> Result<(), SetMiss<'a>> {
        match vm.probe_element_store(feedback, inputs.receiver, inputs.key, inputs.value) {
            Ok(()) => Ok(()),
            Err(miss) => self.probe_miss(vm, inputs, miss),
        }
    }

    /// Only a computed object key needs a site before publication. Other
    /// misses carry their existing reservation or conversion directly out.
    pub(crate) fn probe_miss(
        &self,
        vm: &mut Interpreter,
        inputs: &IndexedSet,
        miss: StoreMiss,
    ) -> Result<(), SetMiss<'a>> {
        if miss != StoreMiss::Object {
            return Err(SetMiss::Element(miss));
        }
        let obj = inputs
            .receiver
            .as_object()
            .expect("ordinary store candidate");
        let unbound = || SetMiss::Element(StoreMiss::Object);
        let slot = self.slot().ok_or_else(unbound)?;
        let atom = slot.bound_atom(vm, obj, inputs.key).ok_or_else(unbound)?;
        match slot
            .native()
            .probe_store(obj, &mut vm.gc_heap, inputs.value)
        {
            NamedStore::Complete => Ok(()),
            pending => Err(SetMiss::Bound(atom, pending)),
        }
    }

    fn slot(&self) -> Option<PropertyFeedbackSlot<'a>> {
        let (function, index) = self.source?;
        function.property_feedback_at(index, PropertyIcKind::Store)
    }
}

impl Interpreter {
    pub(crate) fn finish_indexed_set<'a>(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        site: StoreSite<'a>,
        mut inputs: IndexedSet,
        pending: SetMiss<'a>,
    ) -> Result<(), CommittedValueError> {
        match pending {
            SetMiss::Element(StoreMiss::Reserve(index)) => {
                let array = inputs
                    .receiver
                    .as_array()
                    .expect("protected array reservation");
                return array::finish_dense_reservation(
                    array,
                    &mut self.gc_heap,
                    index,
                    inputs.value,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()));
            }
            SetMiss::Element(pending @ (StoreMiss::Typed(_) | StoreMiss::InvalidTyped)) => {
                let index = match pending {
                    StoreMiss::Typed(index) => Some(index),
                    _ => None,
                };
                let view = inputs
                    .receiver
                    .as_typed_array(&self.gc_heap)
                    .expect("published typed receiver");
                return self.store_typed_element(stack, context, view, index, inputs.value);
            }
            SetMiss::Element(StoreMiss::Object) | SetMiss::Bound(..) => {
                let bound = match pending {
                    SetMiss::Bound(atom, probe) => Some((atom, probe)),
                    _ => None,
                };
                match self.try_keyed_store(stack, site.slot(), &mut inputs, bound)? {
                    StoreAction::Complete => return Ok(()),
                    StoreAction::Reject => {
                        return self
                            .failed_set_result(site.strict, "Cannot assign to property")
                            .map_err(CommittedValueError::JavaScript);
                    }
                    StoreAction::Setter(setter) => {
                        self.run_callable_sync_rooted(
                            stack,
                            Some(context),
                            &setter,
                            inputs.receiver,
                            smallvec::smallvec![inputs.value],
                        )
                        .map_err(CommittedValueError::completed_call)?;
                        return Ok(());
                    }
                    StoreAction::Miss => {}
                }
            }
            SetMiss::Element(StoreMiss::ArrayName) => {
                if self
                    .try_array_name_store(&inputs)
                    .map_err(CommittedValueError::JavaScript)?
                {
                    return Ok(());
                }
            }
            SetMiss::Element(StoreMiss::Other) => {}
        }
        self.observable_indexed_set(stack, context, inputs, site.strict)
    }

    /// Expando creation and replacement are disjoint. An absent bag may
    /// only be created on a protected shell. A bag hit must be own data.
    fn try_array_name_store(&mut self, inputs: &IndexedSet) -> Result<bool, crate::VmError> {
        let array = inputs.receiver.as_array().expect("array name");
        let bag = array::expando_object(array, &self.gc_heap);
        if bag.is_none() && !array::is_ordinary_dense(array, &self.gc_heap) {
            return Ok(false);
        }
        let mut spelling = None;
        let Some(key) = self.array_name_key(inputs.key, &mut spelling) else {
            return Ok(false);
        };
        let Some(bag) = bag else {
            return self.try_add_array_expando(inputs.receiver, key, inputs.value);
        };
        if let crate::property_cache::PropertyLoad::Data(resolved) =
            self.resolve_property_load(bag, key)
            && resolved.hops == 0
            && resolved.is_writable
        {
            object::store_proven_data_slot(bag, &mut self.gc_heap, resolved.hit.slot, inputs.value);
            return Ok(true);
        }
        Ok(false)
    }

    /// Convert directly to the internal property key. An object conversion
    /// can run guest code, so reload both pending words before use.
    fn observable_indexed_set(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        inputs: IndexedSet,
        strict: bool,
    ) -> Result<(), CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let owner = vm.scoped_value(scope, inputs.receiver);
            let pending = vm.scoped_value(scope, inputs.value);
            let mut spelling = Default::default();
            let key = vm.scoped_property_key(stack, context, scope, inputs.key, &mut spelling)?;
            let receiver = vm.escape_scoped(owner);
            // A keyed store that adds a string-keyed property may first leave its
            // receiver in dictionary mode.
            if let Some(mut obj) = receiver.as_object()
                && let Some(atom) = (match &key {
                    VmPropertyKey::Atom(key) => Some(key.atom().id()),
                    _ => key
                        .string_name()
                        .map(|name| crate::isolate_names::names(&vm.gc_heap).lookup(name)),
                })
                && object::keyed_addition_normalizes(obj, &vm.gc_heap, atom)
                && matches!(
                    vm.lookup_own_vm_property_key(obj, &key),
                    crate::object::PropertyLookup::Absent
                )
            {
                crate::object::normalize_before_keyed_addition(&mut obj, &mut vm.gc_heap, atom)
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            }
            let receiver = vm.escape_scoped(owner);
            let value = vm.escape_scoped(pending);
            vm.assign_property(context, stack, receiver, &key, value, strict)
        })
    }
}
