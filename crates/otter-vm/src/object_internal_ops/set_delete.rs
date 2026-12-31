//! `[[Set]]` and `[[Delete]]`.
//!
//! # Contents
//! - Value-level [[Set]] and [[Delete]] for instructions and builtins.
//! - Virtual own properties and shared string or symbol deletion from storage.
//! - Proxy traps, integer-indexed writes and OrdinarySetWithOwnDescriptor.
//! - Setter calls share the same receiver and abrupt completion handling.
//!
//! # Invariants
//! - Delete shares deferred lookup with reads and only roots a target across
//!   a collecting continuation. It receives a converted key. It never coerces, writes a register,
//!   advances the PC or applies a caller's strict-mode policy.
//! - Ordinary resolution stops at the first descriptor or exotic prototype.
//!   Only the receiver can reject creation on extensibility grounds.
//! - Proxy key materialization and trap reentry keep target, value, receiver,
//!   and symbol keys in one handle scope until invariant checks complete.
//! - Own receiver stores never traverse its prototype or call its setter.
//! - Only receiver definition may allocate an expando.
//! - Both Array bodies and branded Array prototypes use the receiver phase
//!   of OrdinarySet, so foreign receivers never mutate the target's length.
//!
//! # See also
//! - `super::define` owns exotic receiver definition.
//! - `super::array_define` owns Array length and index publication.

#![forbid(unsafe_code)]

use crate::native_abi::CommittedValueError;

use crate::activation_stack::ActivationStack;
use crate::{
    ExecutionContext, Interpreter, Local, Value, VmError, VmPropertyKey, abstract_ops, array,
    function_metadata, object,
};

impl Interpreter {
    /// A converted key can be borrowed until the next call or allocation.
    pub(super) fn assignment_key<'a>(
        &self,
        key: &'a VmPropertyKey<'_>,
    ) -> crate::property_atom::AtomizedPropertyKey<'a> {
        match key {
            VmPropertyKey::Symbol(symbol) => crate::property_atom::AtomizedPropertyKey::symbol(
                symbol
                    .minted_atom(&self.gc_heap)
                    .unwrap_or(crate::property_atom::AtomId::NONE),
                symbol.handle(),
            ),
            VmPropertyKey::Atom(key) if key.atom().id() == crate::property_atom::AtomId::NONE => {
                self.atomized_key(key.name())
            }
            VmPropertyKey::Atom(key) => *key,
            VmPropertyKey::String(name) => self.atomized_key(name),
            VmPropertyKey::OwnedString(name) => self.atomized_key(name),
        }
    }

    /// The receiver and RHS are transferred to the rooted call before reentry.
    pub(crate) fn invoke_property_setter(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        setter: Value,
        receiver: Value,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        self.run_callable_sync_rooted(
            stack,
            Some(context),
            &setter,
            receiver,
            smallvec::smallvec![value],
        )
        .map(|_| ())
        .map_err(CommittedValueError::completed_call)
    }

    pub(crate) fn ordinary_delete_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        key: &VmPropertyKey,
        hops: usize,
    ) -> Result<bool, CommittedValueError> {
        if hops >= object::PROTO_CHAIN_HARD_CAP {
            return Ok(true);
        }
        if key.string_name() == Some("length") && self.is_realm_typed_array_length_prototype(target)
        {
            self.activate_typed_array_length_protector();
        }
        self.observe_array_species_key(target, key.string_name());
        if let Some(obj) = target.as_object() {
            if object::state(obj, &self.gc_heap).is_opaque() {
                // Namespace exports and virtual String properties cannot be deleted.
                if let Some(name) = key.string_name()
                    && let Some(url) = self.namespace_for_lookup(stack, obj, name)?
                {
                    return Ok(!self.module_namespace_has_export(&url, name));
                }
                if let Some(string) = object::string_data(obj, &self.gc_heap)
                    && crate::string::exotic::is_virtual_property(string, key)
                {
                    return Ok(false);
                }
            }
            return self
                .delete_own_slot(obj, key)
                .map_err(|err| CommittedValueError::JavaScript(err.into()));
        }
        self.with_handle_scope(|vm, scope| {
            if let Some(proxy) = target.as_proxy() {
                let (underlying, method) = vm.keyed_proxy_method(
                    stack,
                    Some(context),
                    scope,
                    proxy,
                    "deleteProperty",
                    key,
                )?;
                let Some((method, key_root)) = method else {
                    return vm.ordinary_delete_value(
                        stack,
                        context,
                        vm.escape_scoped(underlying),
                        key,
                        hops + 1,
                    );
                };

                let result =
                    vm.call_proxy_method(stack, Some(context), method, &[underlying, key_root])?;
                if !result.to_boolean(&vm.gc_heap) {
                    return Ok(false);
                }
                let key = vm.property_key_after_call(key, key_root)?;
                vm.verify_proxy_absence(
                    stack,
                    Some(context),
                    underlying,
                    &key,
                    hops + 1,
                    "deleteProperty trap returned true",
                )?;
                return Ok(true);
            }
            let target_root = vm.scoped_value(scope, target);
            vm.delete_non_proxy_property(context, target_root, key)
                .map_err(CommittedValueError::JavaScript)
        })
    }

    /// Ordinary storage owns absence, configurability and shape changes.
    /// Do not look up a descriptor before asking the storage to delete it.
    pub(crate) fn delete_own_slot(
        &mut self,
        mut storage: object::JsObject,
        key: &VmPropertyKey<'_>,
    ) -> Result<bool, otter_gc::OutOfMemory> {
        match key {
            VmPropertyKey::Symbol(symbol) => {
                object::delete_symbol(&mut storage, &mut self.gc_heap, *symbol)
            }
            _ => object::delete(
                &mut storage,
                &mut self.gc_heap,
                key.string_name().expect("string key"),
            ),
        }
    }

    fn delete_non_proxy_property(
        &mut self,
        context: &ExecutionContext,
        target_root: Local<'_>,
        key: &VmPropertyKey<'_>,
    ) -> Result<bool, VmError> {
        let target = self.escape_scoped(target_root);
        let name = key.string_name();
        if let Some(array) = target.as_array() {
            return self.delete_array_own_property(array, key);
        }
        if let Some(string) = target.as_string(&self.gc_heap) {
            return Ok(!crate::string::exotic::is_virtual_property(string, key));
        }
        if let Some(view) = target.as_typed_array(&self.gc_heap)
            && let Some(n) = name.and_then(crate::property_dispatch::canonical_numeric_index_string)
        {
            return Ok(
                crate::property_dispatch::typed_array_valid_index(&view, &self.gc_heap, n)
                    .is_none(),
            );
        }
        if target.is_regexp() && name == Some("lastIndex") {
            return Ok(false);
        }

        let callable = if let Some(class) = target.as_class_constructor() {
            if name == Some("prototype") {
                return Ok(false);
            }
            if !self.delete_own_slot(class.statics(&self.gc_heap), key)? {
                return Ok(false);
            }
            // A static name or length can replace the constructor's virtual
            // metadata. Deletion must not reveal that old value again.
            if !matches!(name, Some("name" | "length")) {
                return Ok(true);
            }
            self.escape_scoped(target_root)
                .as_class_constructor()
                .expect("rooted class")
                .ctor(&self.gc_heap)
        } else {
            target
        };
        let owner = callable.as_closure(&self.gc_heap);
        if let Some(id) = callable
            .as_function()
            .or_else(|| owner.map(|closure| closure.cached_function_id))
        {
            if name == Some("prototype")
                && self
                    .function_context(Some(context), id)?
                    .function_has_prototype_property(id)
            {
                return Ok(false);
            }
            return Ok(self.ordinary_function_delete_own_property(owner, id, key)?);
        }
        if let Some(native) = callable.as_native_function() {
            return Ok(match key {
                VmPropertyKey::Symbol(symbol) => {
                    native.delete_own_symbol_property(&mut self.gc_heap, *symbol)?
                }
                _ => native.delete_own_property(&mut self.gc_heap, name.expect("string key"))?,
            });
        }
        if let Some(bound) = callable.as_bound_function() {
            return Ok(if let Some(name) = name {
                function_metadata::bound_delete_own_property(&bound, &mut self.gc_heap, name)?
            } else {
                self.delete_own_slot(
                    function_metadata::bound_own_properties(&bound, &self.gc_heap),
                    key,
                )?
            });
        }
        // The remaining primitive wrappers have no own properties. A hosted
        // object without a bag also has nothing to remove.
        match self.existing_expando(&target) {
            Some(bag) => Ok(self.delete_own_slot(bag, key)?),
            None => Ok(true),
        }
    }

    /// Execute the value-level `[[Set]](key, value, receiver)` operation.
    ///
    /// Specialised exotic objects run their own internal methods above the
    /// generic tail. Every remaining object-like value resolves its own
    /// descriptor, prototype, and receiver phase through the shared internal
    /// method helpers, so interpreter opcodes and JIT slow transitions do not
    /// carry parallel property semantics.
    pub(crate) fn ordinary_set_data_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        key: &VmPropertyKey,
        value: Value,
        receiver: Value,
        hops: usize,
    ) -> Result<bool, CommittedValueError> {
        if hops >= object::PROTO_CHAIN_HARD_CAP {
            return Ok(false);
        }
        if let Some(obj) = target.as_object() {
            let state = object::state(obj, &self.gc_heap);
            if state.is_opaque() {
                // Namespace [[Set]] rejects without evaluating a deferred module.
                if object::module_namespace_env(obj, &self.gc_heap).is_some() {
                    return Ok(false);
                }
                if let Some(string) = object::string_data(obj, &self.gc_heap)
                    && crate::string::exotic::is_virtual_property(string, key)
                {
                    return Ok(false);
                }
            }
            // A branded Array prototype also owns length and indexed writes.
            if !state.is_prototype() || !self.is_array_prototype_object(obj) {
                // §7.3.28 PrivateSet — installing a new private element is a hard
                // TypeError on a non-extensible object, independent of the
                // caller's strict-mode assignment policy. Keep this in the
                // value-level `[[Set]]` authority so interpreter and compiled
                // computed stores cannot diverge.
                if let VmPropertyKey::Symbol(sym) = key
                    && sym.is_private_name()
                    && !state.is_extensible()
                    && object::get_own_symbol_descriptor(obj, &self.gc_heap, *sym).is_none()
                {
                    return Err(CommittedValueError::JavaScript(
                        self.err_type(
                            ("Cannot define private member on a non-extensible object".to_string())
                                .into(),
                        ),
                    ));
                }
                let same_receiver = receiver.as_object() == Some(obj);
                let atom = self.assignment_key(key);
                let (outcome, slot) =
                    object::resolve_assignment(obj, &self.gc_heap, atom, same_receiver);
                return match outcome {
                    object::SetOutcome::InvokeSetter { setter } => {
                        self.invoke_property_setter(stack, context, setter, receiver, value)?;
                        Ok(true)
                    }
                    object::SetOutcome::Reject { .. } => Ok(false),
                    object::SetOutcome::ExoticParent { parent } => self.ordinary_set_data_value(
                        stack,
                        context,
                        parent,
                        key,
                        value,
                        receiver,
                        hops + 1,
                    ),
                    object::SetOutcome::AssignData => {
                        if !same_receiver {
                            return self
                                .ordinary_set_on_receiver(stack, context, key, value, receiver);
                        }
                        if let Some(slot) = slot {
                            object::write_resolved_data(obj, &mut self.gc_heap, atom, slot, value);
                            if let Some(name) = key.string_name() {
                                self.observe_element_prototype_store(obj, name);
                            }
                            return Ok(true);
                        }
                        self.append_data_property(obj, atom, value)
                            .map_err(CommittedValueError::JavaScript)
                    }
                };
            }
        }
        // §10.4.5.5 TypedArray exotic [[Set]]. A canonical numeric
        // key with the typed array itself as receiver runs
        // TypedArraySetElement (§10.4.5.16): the value conversion
        // fires even when the index is invalid, and the result is
        // `true` regardless. With a foreign receiver, an invalid
        // index returns `true` without any write; a valid one falls
        // through to ordinary receiver semantics.
        if let Some(name) = key.string_name()
            && let Some(t) = target.as_typed_array(&self.gc_heap)
        {
            let same_receiver = receiver.as_typed_array_gc() == Some(t.handle());
            if let Some(n) = crate::property_dispatch::canonical_numeric_index_string(name) {
                if same_receiver {
                    let index = crate::property_dispatch::typed_array_integer_index(n);
                    self.store_typed_element(stack, context, t, index, value)?;
                    return Ok(true);
                }
                if crate::property_dispatch::typed_array_valid_index(&t, &self.gc_heap, n).is_none()
                {
                    return Ok(true);
                }
                // The foreign receiver follows the OrdinarySet receiver phase.
                return self.ordinary_set_on_receiver(stack, context, key, value, receiver);
            }
        }
        if let Some(proxy) = target.as_proxy() {
            return self.with_handle_scope(|interp, scope| {
                let value_root = interp.scoped_value(scope, value);
                let receiver_root = interp.scoped_value(scope, receiver);
                let (underlying, method) =
                    interp.keyed_proxy_method(stack, Some(context), scope, proxy, "set", key)?;
                let Some((method, key_root)) = method else {
                    return interp.ordinary_set_data_value(
                        stack,
                        context,
                        interp.escape_scoped(underlying),
                        key,
                        interp.escape_scoped(value_root),
                        interp.escape_scoped(receiver_root),
                        hops + 1,
                    );
                };
                let result = interp.call_proxy_method(
                    stack,
                    Some(context),
                    method,
                    &[underlying, key_root, value_root, receiver_root],
                )?;
                if !result.to_boolean(&interp.gc_heap) {
                    return Ok(false);
                }
                let live_key = interp.property_key_after_call(key, key_root)?;
                let target_desc = interp.ordinary_get_own_property_descriptor_value(
                    stack,
                    Some(context),
                    interp.escape_scoped(underlying),
                    &live_key,
                    hops + 1,
                )?;
                let Some(desc) = target_desc.filter(|d| !d.configurable()) else {
                    return Ok(true);
                };
                let error = match &desc.kind {
                    object::DescriptorKind::Data { value }
                        if !desc.writable()
                            && !abstract_ops::same_value(
                                value,
                                &interp.escape_scoped(value_root),
                                &interp.gc_heap,
                            ) =>
                    {
                        "Proxy set trap reported success but target is non-configurable non-writable with a different value"
                    }
                    object::DescriptorKind::Accessor { setter: None, .. } => "Proxy set trap reported success but target is a non-configurable accessor without a setter",
                    _ => return Ok(true),
                };
                Err(CommittedValueError::JavaScript(
                    interp.err_type(error.into()),
                ))
            });
        }
        // Array bodies, non-indexed views, callables and hosted objects
        // share OrdinarySet. Their virtual properties and storage belong
        // to [[GetOwnProperty]] and [[DefineOwnProperty]].
        if !target.is_object_type() {
            return Ok(false);
        }
        self.with_handle_scope(|vm, scope| {
            let target = vm.scoped_value(scope, target);
            let value = vm.scoped_value(scope, value);
            let receiver = vm.scoped_value(scope, receiver);
            let symbol = vm.scope_key_symbol(scope, key);
            let own = vm.ordinary_get_own_property_descriptor_value(
                stack,
                Some(context),
                vm.escape_scoped(target),
                key,
                hops + 1,
            )?;
            let parent = match &own {
                Some(object::PropertyDescriptor {
                    kind: object::DescriptorKind::Accessor { setter, .. },
                    ..
                }) => {
                    let Some(setter) = setter else {
                        return Ok(false);
                    };
                    vm.invoke_property_setter(
                        stack,
                        context,
                        *setter,
                        vm.escape_scoped(receiver),
                        vm.escape_scoped(value),
                    )?;
                    return Ok(true);
                }
                Some(desc) if !desc.writable() => return Ok(false),
                Some(_) => None,
                None => {
                    let parent = vm
                        .get_prototype_for_op(&vm.escape_scoped(target))
                        .map_err(CommittedValueError::JavaScript)?;
                    (!parent.is_null() && !parent.is_undefined()).then_some(parent)
                }
            };
            let receiver = vm.escape_scoped(receiver);
            let value = vm.escape_scoped(value);
            let key = vm.property_key_after_call(key, symbol)?;
            if let Some(parent) = parent {
                return vm.ordinary_set_data_value(
                    stack,
                    context,
                    parent,
                    &key,
                    value,
                    receiver,
                    hops + 1,
                );
            }
            // Proxy targets were dispatched above. With no reentry, the
            // target's own result also proves presence or absence on itself.
            if abstract_ops::same_value(&vm.escape_scoped(target), &receiver, &vm.gc_heap) {
                return vm.define_own_property_value(
                    stack,
                    context,
                    &receiver,
                    &key,
                    assignment_descriptor(value, own.is_some()),
                );
            }
            vm.ordinary_set_on_receiver(stack, context, &key, value, receiver)
        })
    }

    /// Own data assignment shared with native scoped stores. None requires
    /// exotic internal methods. A refusal is final and never retried.
    pub(crate) fn try_assign_own_data(
        &mut self,
        receiver: Value,
        key: &VmPropertyKey<'_>,
        value: Value,
    ) -> Result<Option<bool>, VmError> {
        if let Some(mut obj) = receiver.as_object() {
            let state = object::state(obj, &self.gc_heap);
            if state.is_opaque() {
                if object::module_namespace_env(obj, &self.gc_heap).is_some() {
                    return Ok(None);
                }
                if let Some(string) = object::string_data(obj, &self.gc_heap)
                    && crate::string::exotic::is_virtual_property(string, key)
                {
                    return Ok(Some(false));
                }
            }
            if state.is_prototype()
                && self.is_array_prototype_object(obj)
                && array::classify_property_key(key) != array::ArrayPropertyKey::Expando
            {
                return Ok(None);
            }
            let accepted = match key {
                VmPropertyKey::Symbol(symbol) => object::ordinary_set_symbol_data_property(
                    &mut obj,
                    &mut self.gc_heap,
                    *symbol,
                    value,
                )?,
                _ => self.ordinary_set_data_property(
                    obj,
                    key.string_name().expect("string key"),
                    value,
                )?,
            };
            return Ok(Some(accepted));
        }
        if let Some(array) = receiver.as_array()
            && array::classify_property_key(key) == array::ArrayPropertyKey::Expando
            && !matches!(key, VmPropertyKey::Symbol(sym) if sym.is_private_name())
        {
            return self.assign_array_expando(array, key, value).map(Some);
        }
        Ok(None)
    }

    /// OrdinarySetWithOwnDescriptor on a distinct receiver. No assumption
    /// about the target's layout or attributes carries over to this object.
    fn ordinary_set_on_receiver(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        key: &VmPropertyKey<'_>,
        value: Value,
        receiver: Value,
    ) -> Result<bool, CommittedValueError> {
        if !receiver.is_object_type() {
            return Ok(false);
        }
        if let Some(accepted) = self
            .try_assign_own_data(receiver, key, value)
            .map_err(CommittedValueError::JavaScript)?
        {
            return Ok(accepted);
        }
        self.with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, receiver);
            let value = vm.scoped_value(scope, value);
            let symbol = vm.scope_key_symbol(scope, key);
            let existing = vm.ordinary_get_own_property_descriptor_value(
                stack,
                Some(context),
                vm.escape_scoped(receiver),
                key,
                0,
            )?;
            if let Some(desc) = &existing
                && (!desc.writable() || !matches!(desc.kind, object::DescriptorKind::Data { .. }))
            {
                return Ok(false);
            }
            let key = vm.property_key_after_call(key, symbol)?;
            vm.define_own_property_value(
                stack,
                context,
                &vm.escape_scoped(receiver),
                &key,
                assignment_descriptor(vm.escape_scoped(value), existing.is_some()),
            )
        })
    }
}

/// Proxy traps observe exactly which attributes are present. An overwrite
/// changes only the value, while creation supplies all three attributes.
fn assignment_descriptor(value: Value, existing: bool) -> object::PartialPropertyDescriptor {
    let default = (!existing).then_some(true);
    object::PartialPropertyDescriptor {
        value: Some(value),
        writable: default,
        enumerable: default,
        configurable: default,
        ..Default::default()
    }
}
