//! Named-property load and store tails.
//!
//! # Contents
//! - Computed presence probes preserve an already excluded own key.
//! - Shared lookup for bytecode reads, method calls and synchronous VM reads.
//! - Assignment for named and computed keys, including primitive bases.
//!
//! # Invariants
//! - Coercion order stays observable-identical to the spec: a receiver or key
//!   that can run user code does so before any cache is consulted.
//! - Branded Array prototypes enter canonical Set before ordinary field
//!   caches, preserving length/index checks and foreign receiver behavior.
//! - Array bodies use their shaped expando only as own storage; live prototype
//!   lookup and accessor calls keep the original Array receiver.
//!
//! # See also
//! - `crate::object_internal_ops` owns committed object internal methods.
//! - `super::jit_runtime` shares their generated miss completions.

use crate::activation_stack::ActivationStack;
use crate::native_abi::CommittedValueError;
use crate::{
    ExecutionContext, Interpreter, Value, VmPropertyKey, property_atom::AtomizedPropertyKey,
    value_kind_name,
};

impl Interpreter {
    /// A successful own probe also answers presence for accessors. A miss
    /// with an atom has already excluded the receiver's own property. Only
    /// the immutable key identity may travel across frame publication.
    pub(crate) fn probe_has_property(
        &mut self,
        key: Value,
        receiver: Value,
    ) -> Result<bool, Option<crate::property_atom::AtomId>> {
        if let Some(array) = receiver.as_array() {
            let index = key
                .as_number()
                .and_then(crate::array::index_from_number)
                .ok_or(None)?;
            return crate::array::plain_dense_has(
                array,
                &self.gc_heap,
                index,
                !self.array_index_accessor_protector,
            )
            .ok_or(None);
        }
        let object = receiver.as_object().ok_or(None)?;
        if crate::object::state(object, &self.gc_heap).is_opaque() {
            return Err(None);
        }
        let string = key.as_string(&self.gc_heap).ok_or(None)?;
        let atom = self.string_key_atom(string).ok_or(None)?;
        let name = crate::isolate_names::names(&self.gc_heap)
            .spelling(atom)
            .ok_or(None)?;
        let key = VmPropertyKey::Atom(AtomizedPropertyKey::new(
            crate::property_atom::PropertyAtom::new(atom),
            name,
        ));
        match self.lookup_own_vm_property_key(object, &key) {
            crate::object::PropertyLookup::Absent => Err(Some(atom)),
            _ => Ok(true),
        }
    }

    /// Check the RHS before observable key coercion. For a proved own miss,
    /// reload the prototype from the live receiver and continue there.
    pub(crate) fn has_property_miss(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        key: Value,
        receiver: Value,
        inherited: Option<crate::property_atom::AtomId>,
    ) -> Result<Value, CommittedValueError> {
        if let Some(atom) = inherited {
            let object = receiver
                .as_object()
                .ok_or(CommittedValueError::Fatal(crate::VmError::InvalidOperand))?;
            let Some(parent) = crate::object::prototype_value(object, &self.gc_heap) else {
                return Ok(Value::FALSE);
            };
            let name = crate::isolate_names::names(&self.gc_heap)
                .spelling(atom)
                .ok_or(CommittedValueError::Fatal(crate::VmError::InvalidOperand))?
                .clone();
            let key = VmPropertyKey::Atom(AtomizedPropertyKey::new(
                crate::property_atom::PropertyAtom::new(atom),
                &name,
            ));
            return self
                .ordinary_has_property_value(stack, Some(context), parent, &key, 1)
                .map(Value::boolean);
        }
        if !receiver.is_object_type() {
            return Err(CommittedValueError::JavaScript(
                crate::VmError::TypeMismatch,
            ));
        }
        self.with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, receiver);
            let mut spelling = Default::default();
            let key = vm.scoped_property_key(stack, context, scope, key, &mut spelling)?;
            let receiver = vm.escape_scoped(receiver);
            if let (Some(proxy), VmPropertyKey::Symbol(symbol)) = (receiver.as_proxy(), &key)
                && symbol.is_private_name()
            {
                return Ok(Value::boolean(
                    vm.proxy_private_find(&proxy, *symbol).is_some(),
                ));
            }
            vm.ordinary_has_property_value(stack, Some(context), receiver, &key, 0)
                .map(Value::boolean)
        })
    }

    /// Resolve a constant `name in receiver` miss without reading the property.
    /// Data, accessors and absence share the descriptor resolution of a load.
    /// Exotics and unresolved accessors use the full `[[HasProperty]]`.
    pub(crate) fn has_named_property_miss(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        receiver: Value,
        key: AtomizedPropertyKey<'_>,
        slot: Option<crate::feedback::PropertyFeedbackSlot<'_>>,
    ) -> Result<bool, CommittedValueError> {
        if !receiver.is_object_type() {
            return Err(CommittedValueError::JavaScript(
                crate::VmError::TypeMismatch,
            ));
        }
        if let (Some(obj), Some(slot)) = (receiver.as_object(), slot) {
            slot.record_miss();
            use crate::cache_ir::Lookup;
            match self.resolve_site_property(
                slot,
                obj,
                key,
                crate::property_ic::PropertyStorageProjection::Receiver,
            ) {
                Lookup::Absent(_) => return Ok(false),
                Lookup::Resume { base, hops } => {
                    return self.ordinary_has_property_value(
                        stack,
                        Some(context),
                        base,
                        &VmPropertyKey::atom(key),
                        hops,
                    );
                }
                Lookup::Unknown => {}
                _ => return Ok(true),
            }
        }
        self.ordinary_has_property_value(
            stack,
            Some(context),
            receiver,
            &VmPropertyKey::atom(key),
            0,
        )
    }

    /// Synchronous consumers need the final value, including any getter result.
    pub(crate) fn load_property_value(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        receiver: Value,
        name: &str,
    ) -> Result<Value, CommittedValueError> {
        self.get_property(stack, context, receiver, name)
    }

    /// Resolve the load half of a fused call. A cache result is final even
    /// when the returned value is not callable. The register owns the receiver
    /// across shape preparation. The method site invokes any returned getter.
    pub(crate) fn load_method_target(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        recv_reg: u16,
        recv_value: Value,
        property_slot: Option<crate::feedback::PropertyFeedbackSlot<'_>>,
        key: AtomizedPropertyKey<'_>,
    ) -> Result<crate::LoadHit, CommittedValueError> {
        use crate::property_cache::{NamedMiss, ProjectedSource};
        let Some(slot) = property_slot else {
            return self.with_handle_scope(|vm, scope| {
                let owner = vm.scoped_value(scope, recv_value);
                vm.resolve_get(
                    stack,
                    Some(context),
                    recv_value,
                    0,
                    owner,
                    &VmPropertyKey::atom(key),
                )
            });
        };
        let hit = if let Some(obj) = recv_value.as_object() {
            slot.native()
                .probe_load_hit(obj, &self.gc_heap)
                .ok_or(NamedMiss::Plain)
        } else if recv_value.is_primitive()
            && !(recv_value.is_string()
                && (key.name() == "length"
                    || crate::object::array_index_property_name(key.name()).is_some()))
        {
            match self
                .primitive_prototype(recv_value)
                .map_err(CommittedValueError::JavaScript)?
            {
                Some(proto) => slot
                    .native()
                    .probe_load_hit(proto, &self.gc_heap)
                    .ok_or(NamedMiss::Primitive(proto)),
                None => Err(NamedMiss::Plain),
            }
        } else if let Some(source) = ProjectedSource::select(self, recv_value, key) {
            source.hit(self, slot).ok_or(NamedMiss::Projected(source))
        } else {
            Err(NamedMiss::Plain)
        };
        match hit {
            Ok(hit) => {
                slot.record_hit();
                Ok(hit)
            }
            Err(miss) => {
                self.resolve_named_load(stack, context, recv_reg, recv_value, key, slot, miss)
            }
        }
    }

    /// GetMethod uses the same GetV as a standalone property read. Nullish
    /// results denote a missing method. Invocation checks callability.
    pub(crate) fn get_method_value_for_call(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        receiver: Value,
        key: AtomizedPropertyKey<'_>,
    ) -> Result<Option<Value>, CommittedValueError> {
        let method = self.get_value(stack, Some(context), receiver, &VmPropertyKey::atom(key))?;
        Ok((!method.is_nullish()).then_some(method))
    }

    /// Full string-keyed `[[Set]]` over any receiver value.
    ///
    /// Object-like receivers enter the single value-level internal-method
    /// funnel in [`Self::ordinary_set_data_value`]. Primitive bases enter at
    /// their wrapper prototype, matching interpreter dispatch without creating
    /// a temporary wrapper; inherited setters remain observable and the
    /// receiver phase rejects as required. Reentrant setters execute
    /// synchronously through the runtime callable boundary while the caller's
    /// published register window remains a moving-GC root.
    pub(crate) fn store_property_value(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        receiver: Value,
        name: &str,
        value: Value,
        strict: bool,
    ) -> Result<(), CommittedValueError> {
        self.assign_property(
            context,
            stack,
            receiver,
            &VmPropertyKey::String(name),
            value,
            strict,
        )
    }

    /// The key is already converted. Keep the original receiver even when
    /// a primitive starts the descriptor search on its intrinsic prototype.
    pub(crate) fn assign_property(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        receiver: Value,
        key: &VmPropertyKey<'_>,
        value: Value,
        strict: bool,
    ) -> Result<(), CommittedValueError> {
        if receiver.is_undefined() || receiver.is_null() || receiver.is_hole() {
            let name = key.string_name().unwrap_or("symbol");
            return Err(CommittedValueError::JavaScript(
                self.err_type(
                    format!(
                        "Cannot set property '{name}' on {}",
                        value_kind_name(&receiver)
                    )
                    .into(),
                ),
            ));
        }
        let target = self
            .primitive_prototype(receiver)
            .map_err(CommittedValueError::JavaScript)?
            .map_or(receiver, Value::object);
        let accepted =
            self.ordinary_set_data_value(stack, context, target, key, value, receiver, 0)?;
        if !accepted && strict {
            let name = key.string_name().unwrap_or("symbol");
            return Err(CommittedValueError::JavaScript(
                self.err_type(format!("Cannot assign to property '{name}'").into()),
            ));
        }
        Ok(())
    }
}
