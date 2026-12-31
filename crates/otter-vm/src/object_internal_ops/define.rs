//! `[[DefineOwnProperty]]` and integrity levels.
//!
//! # Contents
//! - The value-level define entry, indexed Array policy and ordinary expandos.
//! - Function definitions keep implicit metadata, prototype slots and ordinary
//!   property storage separate until the one committed write.
//! - `SetIntegrityLevel` / `TestIntegrityLevel`.
//! - Descriptor round-tripping to and from ordinary objects.
//!
//! # Invariants
//! - An array define keeps `length` and the dense range consistent before it
//!   reports success, so no partially applied descriptor is observable.
//! - A scoped descriptor stores only local handles and flags, never copies
//!   of the moving values it must reload after an allocation.
//! - Expando creation keeps the symbol and descriptor live until installation.
//! - Proxy defines capture the target before GetMethod and materialize the
//!   descriptor object only for an installed trap.
//!
//! # See also
//! - `super::array_define` owns Array descriptors, length and expando policy.
//! - `super::set_delete` owns assignment and receiver definition.

#![forbid(unsafe_code)]

use super::*;
use crate::activation_stack::ActivationStack;
use crate::handles::{HandleScope, Local};
use crate::native_abi::CommittedValueError;
use crate::{
    ExecutionContext, Interpreter, Value, VmError, VmPropertyKey, abstract_ops, array, object,
};

pub(crate) struct ScopedDescriptor<'s> {
    value: Option<Local<'s>>,
    get: Option<Local<'s>>,
    set: Option<Local<'s>>,
    writable: Option<bool>,
    enumerable: Option<bool>,
    configurable: Option<bool>,
}

impl<'s> ScopedDescriptor<'s> {
    pub(crate) fn new(
        vm: &mut Interpreter,
        scope: &'s HandleScope,
        desc: object::PartialPropertyDescriptor,
    ) -> Self {
        Self {
            value: desc.value.map(|v| vm.scoped_value(scope, v)),
            get: desc.get.map(|v| vm.scoped_value(scope, v)),
            set: desc.set.map(|v| vm.scoped_value(scope, v)),
            writable: desc.writable,
            enumerable: desc.enumerable,
            configurable: desc.configurable,
        }
    }

    pub(crate) fn current(&self, vm: &Interpreter) -> object::PartialPropertyDescriptor {
        object::PartialPropertyDescriptor {
            value: self.value.map(|v| vm.escape_scoped(v)),
            get: self.get.map(|v| vm.escape_scoped(v)),
            set: self.set.map(|v| vm.escape_scoped(v)),
            writable: self.writable,
            enumerable: self.enumerable,
            configurable: self.configurable,
        }
    }

    /// FromPropertyDescriptor preserves absent fields and explicit undefined.
    fn to_object(
        &self,
        vm: &mut Interpreter,
        scope: &'s HandleScope,
    ) -> Result<Local<'s>, VmError> {
        let obj = vm.scoped_object(scope)?;
        for (name, field) in [
            ("value", self.value),
            (
                "writable",
                self.writable.map(|v| vm.scoped_boolean(scope, v)),
            ),
            ("get", self.get),
            ("set", self.set),
            (
                "enumerable",
                self.enumerable.map(|v| vm.scoped_boolean(scope, v)),
            ),
            (
                "configurable",
                self.configurable.map(|v| vm.scoped_boolean(scope, v)),
            ),
        ] {
            if let Some(field) = field {
                vm.scoped_set(scope, obj, name, field)?;
            }
        }
        Ok(obj)
    }
}

impl Interpreter {
    /// Object.defineProperty returns the live target. The bytecode discards it.
    pub(crate) fn define_property_or_throw(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        key: Value,
        attributes: Value,
    ) -> Result<Value, CommittedValueError> {
        self.define_property_from_values(stack, context, target, key, attributes)?
            .ok_or_else(|| {
                CommittedValueError::JavaScript(self.err_type("Cannot define property".into()))
            })
    }

    /// Check the target before observable key and descriptor conversion.
    /// Reflect reports refusal as false. Both entry points propagate throws.
    pub(crate) fn define_property_from_values(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        key: Value,
        attributes: Value,
    ) -> Result<Option<Value>, CommittedValueError> {
        if !target.is_object_type() {
            return Err(CommittedValueError::JavaScript(
                self.err_type("defineProperty target must be an object".into()),
            ));
        }
        self.with_handle_scope(|vm, scope| {
            let target = vm.scoped_value(scope, target);
            let attributes = vm.scoped_value(scope, attributes);
            let key = vm.to_property_key_sync(stack, context, key)?;
            let symbol = vm.scope_key_symbol(scope, &key);
            let descriptor = vm.evaluate_to_property_descriptor(
                stack,
                Some(context),
                &vm.escape_scoped(attributes),
            )?;
            let key = vm.property_key_after_call(&key, symbol)?;
            let accepted = vm.define_own_property_value(
                stack,
                context,
                &vm.escape_scoped(target),
                &key,
                descriptor,
            )?;
            Ok(accepted.then(|| vm.escape_scoped(target)))
        })
    }

    /// A callable owns extensibility and its implicit properties. Ordinary
    /// field storage owns validation and publication of all stored overrides.
    pub(crate) fn ordinary_function_define_own_property(
        &mut self,
        stack: &ActivationStack,
        context: &ExecutionContext,
        target: Value,
        function_id: u32,
        key: &VmPropertyKey<'_>,
        descriptor: object::PartialPropertyDescriptor,
    ) -> Result<bool, VmError> {
        let owner = target.as_closure(&self.gc_heap);
        if key.string_name() == Some("prototype")
            && let Some(slot) = self.function_prototype_slot(context, owner, function_id)
        {
            return self.define_function_prototype(stack, owner, function_id, slot, &descriptor);
        }
        let extensible = self.ordinary_function_is_extensible(owner, function_id);
        let bag = self.callable_bag_read(owner, function_id);
        if let VmPropertyKey::Symbol(symbol) = key {
            if let Some(mut bag) = bag {
                return Ok(object::define_symbol(
                    &mut bag,
                    &mut self.gc_heap,
                    *symbol,
                    descriptor,
                    extensible,
                )?);
            }
            if !extensible {
                return Ok(false);
            }
            return self.with_handle_scope(|vm, scope| {
                let symbol = vm.scoped_value(scope, Value::symbol(*symbol));
                let descriptor = ScopedDescriptor::new(vm, scope, descriptor);
                let owner = vm.scoped_value(scope, target);
                let mut bag = vm.create_function_bag(stack, scope, owner, function_id)?;
                let symbol = vm
                    .escape_scoped(symbol)
                    .as_symbol(&vm.gc_heap)
                    .expect("rooted symbol");
                let descriptor = descriptor.current(vm).complete_for_new_property();
                Ok(object::append_symbol(
                    &mut bag,
                    &mut vm.gc_heap,
                    symbol,
                    descriptor,
                )?)
            });
        }
        let name = key.string_name().expect("string key");
        let atom = self.atomized_key(name);
        if let Some(mut bag) = bag
            && let Some(slot) = self.own_property_slot(bag, atom)
        {
            return self.define_own_property_at(&mut bag, atom, Some(slot), descriptor);
        }
        let metadata = function_metadata::ordinary_function_metadata_key(name);
        let deleted =
            metadata.is_some_and(|key| self.ordinary_metadata_deleted(owner, function_id, key));
        let intrinsic = metadata.is_some() && !deleted;
        if !extensible && !intrinsic {
            return Ok(false);
        }
        self.with_handle_scope(|vm, scope| {
            let target = vm.scoped_value(scope, target);
            let descriptor = ScopedDescriptor::new(vm, scope, descriptor);
            let mut bag = match bag {
                Some(bag) => bag,
                None => vm.create_function_bag(stack, scope, target, function_id)?,
            };
            let mut descriptor = descriptor.current(vm);
            if intrinsic {
                // The implicit data descriptor defaults to {false, false, true}.
                // Its value is needed only when a data update omits it.
                descriptor.configurable.get_or_insert(true);
                if !descriptor.is_accessor() && descriptor.value.is_none() {
                    let root = vm.scoped_value(scope, Value::object(bag));
                    descriptor.value =
                        Some(function_metadata::ordinary_function_intrinsic_property(
                            context,
                            &mut vm.gc_heap,
                            function_id,
                            name,
                        )?);
                    bag = vm
                        .escape_scoped(root)
                        .as_object()
                        .expect("rooted property bag");
                }
            }
            let ok = vm.define_own_property_at(&mut bag, atom, None, descriptor)?;
            if ok
                && deleted
                && let Some(key) = metadata
            {
                match vm.escape_scoped(target).as_closure(&vm.gc_heap) {
                    Some(closure) => closure.set_metadata_deleted(&mut vm.gc_heap, key, false),
                    None => {
                        vm.function_deleted_metadata.remove(&(function_id, key));
                    }
                }
            }
            Ok(ok)
        })
    }

    pub(crate) fn define_own_property_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: &Value,
        key: &VmPropertyKey,
        descriptor: object::PartialPropertyDescriptor,
    ) -> Result<bool, CommittedValueError> {
        // Proxy private elements belong to the proxy itself, including after
        // revocation. Defining a private name never invokes a property trap.
        if let VmPropertyKey::Symbol(sym) = key
            && sym.is_private_name()
            && let Some(proxy) = target.as_proxy()
        {
            return proxy
                .define_private(
                    &mut self.gc_heap,
                    sym.handle(),
                    descriptor.value.unwrap_or(Value::undefined()),
                    true,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()));
        }
        // Array index protector, tripped by any indexed property, data or
        // accessor, landing on %Array.prototype% or %Object.prototype% of a
        // realm, and never reset. Every fast element path it guards takes
        // only an array without a sidecar, whose [[Prototype]] is its realm's
        // %Array.prototype%: that object and %Object.prototype% are the whole
        // chain such an array can inherit an index from. An accessor on any
        // other object is unreachable from those arrays, so tripping on it
        // would latch the protector for every array of the page.
        if key
            .string_name()
            .is_some_and(|name| crate::object::array_index_property_name(name).is_some())
            && self.is_realm_element_prototype(*target)
        {
            self.activate_array_index_accessor_protector();
        }
        self.observe_array_species_key(*target, key.string_name());
        // A typed view's `length` resolves through its realm's kind
        // prototype to `%TypedArray.prototype%`'s getter; any definition of
        // `length` on that chain may answer it instead.
        if key.string_name() == Some("length")
            && self.is_realm_typed_array_length_prototype(*target)
        {
            self.activate_typed_array_length_protector();
        }
        // §10.4.6.6 compares against the current binding. Both deferred
        // evaluation and materializing a re-exported namespace may collect.
        if let Some(obj) = target.as_object()
            && object::state(obj, &self.gc_heap).is_opaque()
            && let Some(name) = key.string_name()
            && let Some((url, deferred)) = object::module_namespace(obj, &self.gc_heap)
        {
            if deferred && name == "then" {
                return Ok(false);
            }
            return self.with_handle_scope(|vm, scope| {
                let descriptor = ScopedDescriptor::new(vm, scope, descriptor);
                if deferred {
                    vm.evaluate_deferred_namespace(stack, &url)?;
                }
                let Some(current) = vm
                    .module_namespace_get_binding(&url, name)
                    .map_err(CommittedValueError::JavaScript)?
                else {
                    return Ok(false);
                };
                let descriptor = descriptor.current(vm);
                Ok(descriptor.get.is_none()
                    && descriptor.set.is_none()
                    && descriptor.configurable != Some(true)
                    && descriptor.enumerable != Some(false)
                    && descriptor.writable != Some(false)
                    && descriptor
                        .value
                        .is_none_or(|v| abstract_ops::same_value(&v, &current, &vm.gc_heap)))
            });
        }
        if let Some(proxy) = target.as_proxy() {
            return self.with_handle_scope(|vm, scope| {
                let descriptor = ScopedDescriptor::new(vm, scope, descriptor);
                let (target_root, method) = vm.keyed_proxy_method(
                    stack,
                    Some(context),
                    scope,
                    proxy,
                    "defineProperty",
                    key,
                )?;
                let Some((method, key_root)) = method else {
                    return vm.define_own_property_value(
                        stack,
                        context,
                        &vm.escape_scoped(target_root),
                        key,
                        descriptor.current(vm),
                    );
                };
                let descriptor_object = descriptor
                    .to_object(vm, scope)
                    .map_err(CommittedValueError::JavaScript)?;
                let result = vm.call_proxy_method(
                    stack,
                    Some(context),
                    method,
                    &[target_root, key_root, descriptor_object],
                )?;
                let ok = result.to_boolean(&vm.gc_heap);
                if !ok {
                    return Ok(false);
                }
                let key = vm.property_key_after_call(key, key_root)?;
                let target_desc = vm.ordinary_get_own_property_descriptor_value(
                    stack,
                    Some(context),
                    vm.escape_scoped(target_root),
                    &key,
                    0,
                )?;
                let target_desc = target_desc.map(|desc| {
                    ScopedDescriptor::new(
                        vm,
                        scope,
                        object::PartialPropertyDescriptor::from_full(&desc),
                    )
                });
                let extensible =
                    vm.is_extensible_value(stack, Some(context), &vm.escape_scoped(target_root))?;
                let target_desc =
                    target_desc.map(|desc| desc.current(vm).complete_for_new_property());
                let descriptor = descriptor.current(vm);
                // An omitted configurable attribute is distinct from false.
                let setting_nonconfigurable = descriptor.configurable == Some(false);
                let error = match target_desc.as_ref() {
                    None if !extensible => "Proxy defineProperty trap added a property on a non-extensible target",
                    None if setting_nonconfigurable => "Proxy defineProperty trap added a non-configurable property absent on the target",
                    Some(desc) if desc.configurable() && setting_nonconfigurable => "Proxy defineProperty trap demoted a configurable target descriptor",
                    Some(desc)
                        if !desc.configurable()
                            && desc.is_data()
                            && desc.writable()
                            && descriptor.writable == Some(false) =>
                    {
                        "Proxy defineProperty trap narrowed writable on a non-configurable data target"
                    }
                    Some(desc)
                        if object::validate_descriptor_partial(desc, &descriptor, &vm.gc_heap)
                            .is_none() =>
                    {
                        "Proxy defineProperty trap returned incompatible descriptor"
                    }
                    _ => return Ok(true),
                };
                Err(CommittedValueError::JavaScript(vm.err_type(error.into())))
            });
        }
        if target
            .as_object()
            .is_some_and(|object| self.is_array_prototype_object(object))
            && let Some(name) = key.string_name()
        {
            if name == "length" {
                return self.define_array_length_value(stack, context, *target, descriptor);
            }
            if let Some(index) = object::array_index_property_name(name) {
                return self
                    .define_array_prototype_index(*target, name, index, descriptor)
                    .map_err(CommittedValueError::JavaScript);
            }
        }
        if let Some(mut obj) = target.as_object() {
            return Ok(if let VmPropertyKey::Symbol(sym) = key {
                object::define_own_symbol_property_partial(
                    &mut obj,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            } else {
                if let Some(current) = self
                    .string_object_exotic_descriptor(obj, key)
                    .map_err(CommittedValueError::JavaScript)?
                {
                    return Ok(object::validate_descriptor_partial(
                        &current,
                        &descriptor,
                        &self.gc_heap,
                    )
                    .is_some());
                }
                let k = key
                    .string_name()
                    .expect("non-symbol key has string spelling");
                self.define_own_property_partial(&mut obj, k, descriptor)
                    .map_err(CommittedValueError::JavaScript)?
            });
        }
        if let Some(native) = target.as_native_function() {
            return Ok(if let VmPropertyKey::Symbol(sym) = key {
                native
                    .define_own_symbol_property(&mut self.gc_heap, *sym, descriptor)
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            } else {
                let k = key
                    .string_name()
                    .expect("non-symbol key has string spelling");
                native
                    .define_own_property_partial(&mut self.gc_heap, k, descriptor)
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            });
        }
        if let Some(bound) = target.as_bound_function() {
            let Some(k) = key.string_name() else {
                let VmPropertyKey::Symbol(sym) = key else {
                    return Ok(false);
                };
                // Symbol-keyed own properties are ordinary entries of the
                // bound function's own-property bag.
                let mut bag = crate::function_metadata::bound_own_properties(&bound, &self.gc_heap);
                return object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()));
            };
            return function_metadata::bound_define_own_property(
                &bound,
                &mut self.gc_heap,
                k,
                descriptor,
            )
            .map_err(|error| CommittedValueError::JavaScript(error.into()));
        }
        if let Some(class) = target.as_class_constructor() {
            let mut statics = class.statics(&self.gc_heap);
            return Ok(if let VmPropertyKey::Symbol(sym) = key {
                object::define_own_symbol_property_partial(
                    &mut statics,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            } else {
                let k = key
                    .string_name()
                    .expect("non-symbol key has string spelling");
                self.define_own_property_partial(&mut statics, k, descriptor)
                    .map_err(CommittedValueError::JavaScript)?
            });
        }
        if let Some(fid) = target.as_function().or_else(|| {
            target
                .as_closure(&self.gc_heap)
                .map(|c| c.cached_function_id)
        }) {
            return self
                .ordinary_function_define_own_property(
                    stack, context, *target, fid, key, descriptor,
                )
                .map_err(CommittedValueError::JavaScript);
        }
        if let Some(regexp) = target.as_regexp()
            && key.string_name() == Some("lastIndex")
        {
            let current = object::PropertyDescriptor::data(
                regexp.last_index_value(&self.gc_heap),
                regexp.last_index_writable(&self.gc_heap),
                false,
                false,
            );
            let Some(updated) =
                object::validate_descriptor_partial(&current, &descriptor, &self.gc_heap)
            else {
                return Ok(false);
            };
            let object::DescriptorKind::Data { value } = &updated.kind else {
                return Ok(false);
            };
            regexp.set_last_index_value(&mut self.gc_heap, *value);
            regexp.set_last_index_writable(&mut self.gc_heap, updated.writable());
            return Ok(true);
        }
        if let Some(arr) = target.as_array() {
            return match array::classify_property_key(key) {
                array::ArrayPropertyKey::Length => {
                    self.define_array_length_value(stack, context, *target, descriptor)
                }
                array::ArrayPropertyKey::Index(index) => self
                    .define_array_index_property(arr, index, descriptor)
                    .map_err(CommittedValueError::JavaScript),
                array::ArrayPropertyKey::Expando => self
                    .define_array_expando_property(arr, key, descriptor)
                    .map_err(CommittedValueError::JavaScript),
            };
        }
        if let Some(t) = target.as_typed_array(&self.gc_heap)
            && let Some(n) = key
                .string_name()
                .and_then(crate::property_dispatch::canonical_numeric_index_string)
        {
            let Some(idx) = crate::property_dispatch::typed_array_valid_index(&t, &self.gc_heap, n)
            else {
                return Ok(false);
            };
            if descriptor.configurable == Some(false)
                || descriptor.enumerable == Some(false)
                || descriptor.writable == Some(false)
                || descriptor.is_accessor()
            {
                return Ok(false);
            }
            if let Some(value) = descriptor.value {
                // §10.4.5.3 step f — SetTypedArrayElement converts the
                // descriptor value with ToNumber / ToBigInt (firing
                // its coercion and throwing for a Symbol / cross-type)
                // before storing it.
                self.store_typed_element(stack, context, t, Some(idx), value)?;
            }
            return Ok(true);
        }
        // The property bag is materialized only for a definition. Symbol
        // identity and the incoming descriptor survive that allocation.
        self.with_handle_scope(|vm, scope| {
            let symbol = vm.scope_key_symbol(scope, key);
            let descriptor = ScopedDescriptor::new(vm, scope, descriptor);
            let Some(mut bag) = vm
                .ensure_expando(target)
                .map_err(CommittedValueError::JavaScript)?
            else {
                return Ok(false);
            };
            let descriptor = descriptor.current(vm);
            if let Some(symbol) = symbol {
                let symbol = vm
                    .escape_scoped(symbol)
                    .as_symbol(&vm.gc_heap)
                    .expect("rooted Symbol key");
                object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut vm.gc_heap,
                    symbol,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))
            } else {
                vm.define_own_property_partial(
                    &mut bag,
                    key.string_name().expect("string key"),
                    descriptor,
                )
                .map_err(CommittedValueError::JavaScript)
            }
        })
    }

    /// The allocating counterpart of [Self::existing_expando].
    fn ensure_expando(&mut self, target: &Value) -> Result<Option<object::JsObject>, VmError> {
        use crate::property_dispatch as props;
        let bag = if let Some(re) = target.as_regexp() {
            props::regexp_ensure_expando_pub(&mut self.gc_heap, &re)?
        } else if target.is_map()
            || target.is_set()
            || target.is_weak_map()
            || target.is_weak_set()
            || target.is_generator()
        {
            self.collection_ensure_expando(target)?
        } else if let Some(promise) = target.as_promise() {
            props::promise_ensure_expando_pub(&mut self.gc_heap, &promise)?
        } else if let Some(view) = target.as_data_view() {
            props::data_view_ensure_expando_pub(&mut self.gc_heap, &view)?
        } else if let Some(buffer) = target.as_array_buffer() {
            props::array_buffer_ensure_expando_pub(&mut self.gc_heap, &buffer)?
        } else if let Some(typed) = target.as_typed_array(&self.gc_heap) {
            props::typed_array_ensure_expando_pub(&mut self.gc_heap, &typed)?
        } else if let Some(temporal) = target.as_temporal(&self.gc_heap) {
            props::temporal_ensure_expando_pub(&mut self.gc_heap, &temporal)?
        } else if target.is_intl() || target.is_iterator() {
            return self.ensure_non_gc_exotic_user_props(target);
        } else {
            return Ok(None);
        };
        Ok(Some(bag))
    }

    /// §7.3.15 `SetIntegrityLevel(O, level)`.
    ///
    /// Runs through value-level internal methods so Proxy traps see
    /// `ownKeys`, `preventExtensions`, `getOwnPropertyDescriptor`, and
    /// `defineProperty` in the spec order.
    ///
    /// Every step can allocate (the key list, attribute sidecars, trap
    /// results), so the target and each key live in a handle scope and are
    /// re-read after every call; `target` holds the live value on return.
    pub(crate) fn set_integrity_level_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: &mut Value,
        level: ObjectIntegrityLevel,
    ) -> Result<bool, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let target_handle = interp.scoped_value(scope, *target);
            let result = (|| {
                // §7.3.15 steps 3-4 — `[[PreventExtensions]]` runs *before*
                // `[[OwnPropertyKeys]]` (observable through Proxy trap order).
                let live = interp.escape_scoped(target_handle);
                if !interp.prevent_extensions_value(stack, Some(context), &live)? {
                    return Ok(false);
                }
                let live = interp.escape_scoped(target_handle);
                let keys = interp.own_property_keys_value(stack, context, &live)?;
                let keys = keys
                    .into_iter()
                    .map(|key| interp.scoped_value(scope, key))
                    .collect::<Vec<_>>();
                for key_handle in keys {
                    let key_value = interp.escape_scoped(key_handle);
                    let key = property_key_from_value(&key_value, &interp.gc_heap)
                        .map_err(CommittedValueError::JavaScript)?;
                    let descriptor = match level {
                        ObjectIntegrityLevel::Sealed => object::PartialPropertyDescriptor {
                            configurable: Some(false),
                            ..Default::default()
                        },
                        ObjectIntegrityLevel::Frozen => {
                            let live = interp.escape_scoped(target_handle);
                            let current = interp.ordinary_get_own_property_descriptor_value(
                                stack,
                                Some(context),
                                live,
                                &key,
                                0,
                            )?;
                            let Some(current) = current else {
                                continue;
                            };
                            let mut desc = object::PartialPropertyDescriptor {
                                configurable: Some(false),
                                ..Default::default()
                            };
                            if current.is_data() {
                                desc.writable = Some(false);
                            }
                            desc
                        }
                    };
                    // §7.3.15 step 5.b / 6.b use DefinePropertyOrThrow, so a
                    // rejected redefinition throws a TypeError rather than
                    // making `SetIntegrityLevel` report `false`. This is what
                    // makes `Object.freeze`/`seal` throw on a non-empty
                    // TypedArray: its integer-indexed elements cannot be made
                    // non-configurable / non-writable, so
                    // `[[DefineOwnProperty]]` returns false.
                    let live = interp.escape_scoped(target_handle);
                    if !interp.define_own_property_value(stack, context, &live, &key, descriptor)? {
                        return Err(CommittedValueError::JavaScript(
                            interp.err_type(
                                ("Cannot redefine property during SetIntegrityLevel".to_string())
                                    .into(),
                            ),
                        ));
                    }
                }
                Ok(true)
            })();
            *target = interp.escape_scoped(target_handle);
            result
        })
    }

    /// §7.3.16 `TestIntegrityLevel(O, level)`.
    ///
    /// Uses internal methods for Proxy targets, preserving observable
    /// trap order and symbol keys from `[[OwnPropertyKeys]]`. The target and
    /// keys are scoped across every step for the same reason as
    /// [`Self::set_integrity_level_value`].
    pub(crate) fn test_integrity_level_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: &Value,
        level: ObjectIntegrityLevel,
    ) -> Result<bool, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let target_handle = interp.scoped_value(scope, *target);
            let live = interp.escape_scoped(target_handle);
            if interp.is_extensible_value(stack, Some(context), &live)? {
                return Ok(false);
            }
            let live = interp.escape_scoped(target_handle);
            let keys = interp.own_property_keys_value(stack, context, &live)?;
            let keys = keys
                .into_iter()
                .map(|key| interp.scoped_value(scope, key))
                .collect::<Vec<_>>();
            for key_handle in keys {
                let key_value = interp.escape_scoped(key_handle);
                let key = property_key_from_value(&key_value, &interp.gc_heap)
                    .map_err(CommittedValueError::JavaScript)?;
                let live = interp.escape_scoped(target_handle);
                let desc = interp.ordinary_get_own_property_descriptor_value(
                    stack,
                    Some(context),
                    live,
                    &key,
                    0,
                )?;
                let Some(desc) = desc else {
                    continue;
                };
                if desc.configurable() {
                    return Ok(false);
                }
                if matches!(level, ObjectIntegrityLevel::Frozen)
                    && desc.is_data()
                    && desc.writable()
                {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    pub(crate) fn define_array_index_property(
        &mut self,
        arr: array::JsArray,
        idx: u32,
        descriptor: object::PartialPropertyDescriptor,
    ) -> Result<bool, VmError> {
        let current = self.array_own_index_descriptor(arr, idx);

        let old_len = array::len(arr, &self.gc_heap);
        if current.is_none() {
            if !array::is_extensible(arr, &self.gc_heap)
                || (idx as usize >= old_len && !array::length_writable(arr, &self.gc_heap))
            {
                return Ok(false);
            }
            let completed = descriptor.complete_for_new_property();
            // §10.4.2.1 step 3 — the element is defined first; `length`
            // follows from the array the definition left current.
            let arr = self.store_array_index_descriptor(arr, idx, completed)?;
            if idx as usize >= old_len {
                array::set_length(arr, &mut self.gc_heap, idx as usize + 1)
                    .map_err(|_| VmError::TypeMismatch)?;
            }
            return Ok(true);
        }

        let current = current.expect("current descriptor is present");
        let Some(updated) =
            object::validate_descriptor_partial(&current, &descriptor, &self.gc_heap)
        else {
            return Ok(false);
        };
        self.store_array_index_descriptor(arr, idx, updated)?;
        Ok(true)
    }

    /// Install a validated descriptor for array index `idx` and return the
    /// array's current handle: growing dense storage or creating the sidecar
    /// may collect, so the array stays rooted across every step.
    pub(crate) fn store_array_index_descriptor(
        &mut self,
        arr: array::JsArray,
        idx: u32,
        descriptor: object::PropertyDescriptor,
    ) -> Result<array::JsArray, VmError> {
        self.with_handle_scope(|interp, scope| {
            let root = interp.scoped_value(scope, Value::array(arr));
            let (first, second) = match &descriptor.kind {
                object::DescriptorKind::Data { value } => {
                    (Some(interp.scoped_value(scope, *value)), None)
                }
                object::DescriptorKind::Accessor { getter, setter } => (
                    getter.map(|value| interp.scoped_value(scope, value)),
                    setter.map(|value| interp.scoped_value(scope, value)),
                ),
            };
            let current = |interp: &Interpreter| {
                interp
                    .escape_scoped(root)
                    .as_array()
                    .ok_or(VmError::InvalidOperand)
            };
            match descriptor.kind {
                object::DescriptorKind::Data { .. } => {
                    let value = interp.escape_scoped(first.expect("data descriptor value"));
                    array::delete_index_accessor(current(interp)?, &mut interp.gc_heap, idx);
                    array::define_index_value(
                        current(interp)?,
                        &mut interp.gc_heap,
                        idx as usize,
                        value,
                    )
                    .map_err(|_| VmError::TypeMismatch)?;
                    // An absent entry reads back as a default data element, so
                    // the common `CreateDataProperty` keeps the array free of a
                    // sidecar and on the dense paths generated code proves.
                    if descriptor.flags == object::PropertyFlags::data_default() {
                        array::clear_index_flags(current(interp)?, &mut interp.gc_heap, idx);
                        return current(interp);
                    }
                }
                object::DescriptorKind::Accessor { .. } => {
                    let getter = first.map(|value| interp.escape_scoped(value));
                    let setter = second.map(|value| interp.escape_scoped(value));
                    array::set_index_accessor(
                        current(interp)?,
                        &mut interp.gc_heap,
                        idx,
                        getter,
                        setter,
                    )?;
                }
            }
            array::set_index_flags(current(interp)?, &mut interp.gc_heap, idx, descriptor.flags)?;
            current(interp)
        })
    }
}
