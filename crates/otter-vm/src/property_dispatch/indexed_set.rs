//! Probe a computed assignment and finish its miss after publication.
//!
//! # Contents
//! - [StoreMiss] carries a single resolved IC slot only for ordinary objects.
//! - [IndexedSet] carries copies of the three inputs, never a frame borrow.
//! - [Interpreter::probe_element_store] probes the receiver before publication.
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
use crate::native_abi::CommittedValueError;
use crate::{ExecutionContext, Interpreter, Value, VmPropertyKey, array, object};

pub(crate) struct IndexedSet {
    pub(crate) receiver: Value,
    pub(crate) key: Value,
    pub(crate) value: Value,
}

impl Interpreter {
    pub(crate) fn finish_indexed_set<'a>(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        strict: bool,
        mut inputs: IndexedSet,
        pending: StoreMiss<'a>,
    ) -> Result<(), CommittedValueError> {
        match pending {
            StoreMiss::Reserve(index) => {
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
            StoreMiss::Typed(index) => {
                let view = inputs
                    .receiver
                    .as_typed_array(&self.gc_heap)
                    .expect("published typed receiver");
                return self.store_typed_element(stack, context, view, index, inputs.value);
            }
            StoreMiss::Object { slot, bound } => {
                match self.try_keyed_store(stack, slot, &mut inputs, bound)? {
                    StoreAction::Complete => return Ok(()),
                    StoreAction::Reject => {
                        return self
                            .failed_set_result(strict, "Cannot assign to property")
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
            StoreMiss::ArrayName => {
                if self
                    .try_array_name_store(&inputs)
                    .map_err(CommittedValueError::JavaScript)?
                {
                    return Ok(());
                }
            }
            StoreMiss::Other => {}
        }
        self.observable_indexed_set(stack, context, inputs, strict)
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
