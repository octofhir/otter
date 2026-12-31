//! Named-property misses after publication.
//!
//! # Contents
//! - Named lookup, setter selection and field or transition commits.
//! - The strictness and failed-`[[Set]]` helpers they share.
//!
//! # Invariants
//! - Dispatch handles dense, numeric view and shared string reads before publication.
//! - Named loads resolve to a value or a getter. Dispatch owns the register,
//!   continuation and PC for both named reads and writes.
//! - Store IC allocation failures propagate before fallback or PC advancement;
//!   ordinary guard misses leave receiver and operands unchanged.
//! - Ordinary named reads never migrate a chain in advance. A partial proof
//!   resumes at the first unchecked base. Only reusable answers train the site.
//! - A primitive lookup keeps the original receiver for its getter.
//! - Existing own data commits before any allocating transition preparation.
//! - Named stores arrive with verified registers, one resolved key and the
//!   feedback slot already probed. Transition preparation forwards both inputs.
//! - Primitive stores begin at the intrinsic prototype. A setter receives the
//!   original primitive. A data assignment rejects before changing its prototype.
//! - Branded Array prototypes complete through canonical Set before cache
//!   probes or ordinary descriptor publication; Array length coercion owns
//!   its effect.
//!
//! # See also
//! - `property_ic` for guarded store completion and allocation-failure handling.

use crate::native_abi::CommittedValueError;

use crate::activation_stack::ActivationStack;
use crate::{
    ExecutionContext, Interpreter, LoadHit, Value, VmError, VmPropertyKey, object,
    property_atom::AtomizedPropertyKey, read_register,
};

impl Interpreter {
    /// Complete a named load after the register probe. Only published frames
    /// can prepare a lookup start or cache a handler. Return getters uncalled.
    #[inline(never)]
    pub(crate) fn resolve_named_load(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        obj_reg: u16,
        atomized_key: AtomizedPropertyKey<'_>,
        slot: crate::feedback::PropertyFeedbackSlot<'_>,
        pending: crate::property_cache::NamedMiss,
    ) -> Result<LoadHit, CommittedValueError> {
        use crate::property_cache::NamedMiss;
        let top_idx = stack.len() - 1;
        let receiver =
            read_register(&stack[top_idx], obj_reg).map_err(CommittedValueError::Fatal)?;
        let (current, base, hops) = match (pending, receiver.as_object()) {
            (NamedMiss::Projected(source), _) => {
                let cursor = match self.finish_projection(source, slot, receiver, atomized_key) {
                    Ok(hit) => return Ok(hit),
                    Err(cursor) => cursor,
                };
                // Function bag preparation may have moved the receiver.
                let current =
                    read_register(&stack[top_idx], obj_reg).map_err(CommittedValueError::Fatal)?;
                let (base, hops) = cursor.unwrap_or((current, 0));
                (current, base, hops)
            }
            (NamedMiss::Plain, None) => (receiver, receiver, 0),
            (NamedMiss::Plain, Some(obj)) | (NamedMiss::Primitive(obj), _) => {
                slot.record_miss();
                let lookup = self.resolve_site_property(
                    slot,
                    obj,
                    atomized_key,
                    crate::property_ic::PropertyStorageProjection::Receiver,
                );
                match lookup.into_load_hit() {
                    Ok(hit) => {
                        if receiver.is_object()
                            && matches!(hit, LoadHit::Getter(_))
                            && self.jit_hook.is_some()
                        {
                            let frame = &stack[top_idx];
                            self.note_accessor_target(
                                context,
                                frame.function_id,
                                frame.pc,
                                obj,
                                atomized_key,
                                false,
                            );
                        }
                        return Ok(hit);
                    }
                    Err(cursor) => {
                        let (base, hops) = cursor.unwrap_or((Value::object(obj), 0));
                        (receiver, base, hops + usize::from(!receiver.is_object()))
                    }
                }
            }
        };
        self.with_handle_scope(|vm, scope| {
            let owner = vm.scoped_value(scope, current);
            vm.resolve_get(
                stack,
                Some(context),
                base,
                hops,
                owner,
                &VmPropertyKey::atom(atomized_key),
            )
        })
    }

    pub(crate) fn failed_set_result(
        &self,
        strict: bool,
        message: impl Into<Box<str>>,
    ) -> Result<(), VmError> {
        if strict {
            Err(self.err_type(message.into()))
        } else {
            Ok(())
        }
    }

    /// Finish an object miss or enter the value-level [[Set]] once. A setter
    /// returned to dispatch has not run and no allocation has intervened.
    pub(crate) fn store_named_property(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        mut receiver: Value,
        key: AtomizedPropertyKey<'_>,
        mut value: Value,
        slot: crate::feedback::PropertyFeedbackSlot<'_>,
        strict: bool,
    ) -> Result<Option<Value>, CommittedValueError> {
        use super::StoreAction;
        if let Some(mut obj) = receiver.as_object() {
            let eligible = !self.is_array_prototype_object(obj)
                && object::supports_fast_property_ic(obj, &self.gc_heap);
            if eligible {
                slot.record_miss();
            }
            slot.record_attempt();
            if eligible && !object::state(obj, &self.gc_heap).is_prototype() {
                match self.resolve_store(stack, &mut obj, key, &mut value, Some(slot), None)? {
                    StoreAction::Complete => return Ok(None),
                    StoreAction::Setter(setter) => return Ok(Some(setter)),
                    StoreAction::Reject => {
                        self.failed_set_result(strict, "Cannot assign to property")
                            .map_err(CommittedValueError::JavaScript)?;
                        return Ok(None);
                    }
                    StoreAction::Miss => receiver = Value::object(obj),
                }
            }
        }
        self.assign_property(
            context,
            stack,
            receiver,
            &VmPropertyKey::atom(key),
            value,
            strict,
        )?;
        Ok(None)
    }
}
