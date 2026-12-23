//! `[[DefineOwnProperty]]` and integrity levels.
//!
//! # Contents
//! - The value-level define entry, indexed Array policy and ordinary expandos.
//! - `SetIntegrityLevel` / `TestIntegrityLevel`.
//! - Descriptor round-tripping to and from ordinary objects.
//!
//! # Invariants
//! - An array define keeps `length` and the dense range consistent before it
//!   reports success, so no partially applied descriptor is observable.
//! - A scoped descriptor stores only local handles and flags, never copies
//!   of the moving values it must reload after an allocation.
//! - Proxy defines keep the proxy, target, key value, and both descriptors
//!   rooted across trap argument construction, reentry, and invariant checks.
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
use smallvec::SmallVec;

struct ScopedDescriptor<'s> {
    value: Option<Local<'s>>,
    get: Option<Local<'s>>,
    set: Option<Local<'s>>,
    writable: Option<bool>,
    enumerable: Option<bool>,
    configurable: Option<bool>,
}

impl<'s> ScopedDescriptor<'s> {
    fn new(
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

    fn current(&self, vm: &Interpreter) -> object::PartialPropertyDescriptor {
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
    /// Evaluate and define a descriptor for either Object or Reflect. The caller
    /// has checked the target's type. Its identity, the attributes and a computed
    /// Symbol key stay live across coercion, getters and proxy traps.
    pub(crate) fn define_property_from_arguments(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        args: crate::ValueWindow<'_>,
    ) -> Result<Option<Value>, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let target = vm.scoped_value(scope, *args.first().expect("checked object target"));
            let attributes =
                vm.scoped_value(scope, args.get(2).copied().unwrap_or(Value::undefined()));
            let mut key = vm.evaluate_to_property_key(
                stack,
                context,
                args.get(1).unwrap_or(&Value::undefined()),
            )?;
            let symbol = match &key {
                VmPropertyKey::Symbol(symbol) => {
                    Some(vm.scoped_value(scope, Value::symbol(*symbol)))
                }
                _ => None,
            };
            let descriptor = vm.evaluate_to_property_descriptor(
                stack,
                Some(context),
                &vm.escape_scoped(attributes),
            )?;
            if let Some(symbol) = symbol {
                key = VmPropertyKey::Symbol(
                    vm.escape_scoped(symbol)
                        .as_symbol(&vm.gc_heap)
                        .expect("rooted Symbol key"),
                );
            }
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

    /// Reload all present descriptor fields after an allocating step.
    pub(crate) fn with_scoped_descriptor<T, E>(
        &mut self,
        descriptor: object::PartialPropertyDescriptor,
        step: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<(T, object::PartialPropertyDescriptor), E> {
        self.with_handle_scope(|vm, scope| {
            let descriptor = ScopedDescriptor::new(vm, scope, descriptor);
            let result = step(vm)?;
            Ok((result, descriptor.current(vm)))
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
            self.proxy_private_upsert(&proxy, *sym, descriptor.value.unwrap_or(Value::undefined()));
            return Ok(true);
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
        let (target, descriptor) = self.with_handle_scope(
            |interp, scope| -> Result<(Value, object::PartialPropertyDescriptor), CommittedValueError> {
                let target_handle = interp.scoped_value(scope, *target);
                let descriptor = ScopedDescriptor::new(interp, scope, descriptor);
                let current = interp.escape_scoped(target_handle);
                interp.ensure_deferred_namespace_ready(
                    stack,
                    context,
                    &current,
                    !Self::deferred_key_is_symbol_like(key),
                )?;
                Ok((interp.escape_scoped(target_handle), descriptor.current(interp)))
            },
        )?;
        let target = &target;
        // §10.4.6.6 [[DefineOwnProperty]] — a namespace export is a fixed
        // `{writable:true, enumerable:true, configurable:false}` data
        // property; a define on a string export succeeds only if it
        // requests no change to those attributes or the value. Adding a
        // new name fails. Symbol keys fall through to the ordinary
        // (non-extensible) define on the namespace's own properties.
        if let Some(obj) = target.as_object()
            && let Some(env) = object::module_namespace_env(obj, &self.gc_heap)
            && let Some(name) = key.string_name()
        {
            let Some(current) = object::get(env, &self.gc_heap, name) else {
                return Ok(false);
            };
            let value_ok = match descriptor.value {
                Some(v) => abstract_ops::same_value(&v, &current, &self.gc_heap),
                None => true,
            };
            let ok = descriptor.get.is_none()
                && descriptor.set.is_none()
                && descriptor.configurable != Some(true)
                && descriptor.enumerable != Some(false)
                && descriptor.writable != Some(false)
                && value_ok;
            return Ok(ok);
        }
        if let Some(proxy) = target.as_proxy() {
            if proxy.is_revoked(&self.gc_heap) {
                return Err(CommittedValueError::JavaScript(
                    self.err_type(
                        ("Cannot perform 'defineProperty' on a proxy that has been revoked"
                            .to_string())
                        .into(),
                    ),
                ));
            }
            return self.with_handle_scope(|vm, scope| {
                let proxy_root = vm.scoped_value(scope, *target);
                let target_root = vm.scoped_value(scope, proxy.target(&vm.gc_heap));
                let descriptor = ScopedDescriptor::new(vm, scope, descriptor);
                let key_value = vm
                    .vm_property_key_to_value(key)
                    .map_err(CommittedValueError::JavaScript)?;
                let key_root = vm.scoped_value(scope, key_value);
                let descriptor_object = descriptor.to_object(vm, scope)
                    .map_err(CommittedValueError::JavaScript)?;
                let trap_args: SmallVec<[Value; 8]> = smallvec::smallvec![
                    vm.escape_scoped(target_root),
                    vm.escape_scoped(key_root),
                    vm.escape_scoped(descriptor_object),
                ];
                let proxy = vm
                    .escape_scoped(proxy_root)
                    .as_proxy()
                    .ok_or(VmError::InvalidOperand)
                    .map_err(CommittedValueError::Fatal)?;
                match vm.invoke_proxy_trap(
                    stack,
                    Some(context),
                    &proxy,
                    "defineProperty",
                    trap_args,
                )? {
                    crate::object_internal_ops::ProxyTrap::Trapped(result) => {
                        let ok = result.to_boolean(&vm.gc_heap);
                        if !ok {
                            return Ok(false);
                        }
                        let mut target_desc = vm.ordinary_get_own_property_descriptor_value(
                            stack,
                            Some(context),
                            vm.escape_scoped(target_root),
                            key,
                            0,
                        )?;
                        let target_payloads = target_desc.as_ref().map(|desc| match desc.kind {
                            object::DescriptorKind::Data { value } => {
                                [Some(vm.scoped_value(scope, value)), None]
                            }
                            object::DescriptorKind::Accessor { getter, setter } => [
                                getter.map(|v| vm.scoped_value(scope, v)),
                                setter.map(|v| vm.scoped_value(scope, v)),
                            ],
                        });
                        let extensible = vm.is_extensible_value(
                            stack,
                            Some(context),
                            &vm.escape_scoped(target_root),
                        )?;
                        if let (Some(desc), Some([first, second])) = (&mut target_desc, target_payloads)
                        {
                            desc.kind = match desc.kind {
                                object::DescriptorKind::Accessor { .. } => {
                                    object::DescriptorKind::Accessor {
                                        getter: first.map(|v| vm.escape_scoped(v)),
                                        setter: second.map(|v| vm.escape_scoped(v)),
                                    }
                                }
                                object::DescriptorKind::Data { .. } => object::DescriptorKind::Data {
                                    value: vm.escape_scoped(first.expect("data descriptor value")),
                                },
                            };
                        }
                        let descriptor = descriptor.current(vm);
                        // §10.5.6 step 16 — settingConfigFalse is true only
                        // when the descriptor EXPLICITLY carries
                        // [[Configurable]]: false; an absent field never
                        // counts (Reflect.set's receiver-define passes
                        // partial descriptors).
                        let setting_config_false = matches!(descriptor.configurable, Some(false));
                        match target_desc.as_ref() {
                            None => {
                                if !extensible {
                                    return Err(CommittedValueError::JavaScript(vm.err_type((
                                                "Proxy defineProperty trap added a property on a non-extensible target"
                                                    .to_string()).into())));
                                }
                                if setting_config_false {
                                    return Err(CommittedValueError::JavaScript(vm.err_type((
                                                "Proxy defineProperty trap added a non-configurable property absent on the target"
                                                    .to_string()).into())));
                                }
                            }
                            Some(target_desc) => {
                                let target_configurable = target_desc.configurable();
                                if !target_configurable && matches!(descriptor.configurable, Some(true))
                                {
                                    return Err(CommittedValueError::JavaScript(vm.err_type((
                                                "Proxy defineProperty trap relaxed a non-configurable target descriptor"
                                                    .to_string()).into())));
                                }
                                if target_configurable && matches!(descriptor.configurable, Some(false))
                                {
                                    return Err(CommittedValueError::JavaScript(vm.err_type((
                                                "Proxy defineProperty trap demoted a configurable target descriptor"
                                                    .to_string()).into())));
                                }
                                if !target_configurable
                                    && target_desc.is_data()
                                    && target_desc.writable()
                                    && matches!(descriptor.writable, Some(false))
                                {
                                    return Err(CommittedValueError::JavaScript(vm.err_type((
                                                "Proxy defineProperty trap narrowed writable on a non-configurable data target"
                                                    .to_string()).into())));
                                }
                                if !is_compatible_partial_descriptor(
                                    target_desc,
                                    &descriptor,
                                    &vm.gc_heap,
                                ) {
                                    return Err(CommittedValueError::JavaScript(vm.err_type(
                                        ("Proxy defineProperty trap returned incompatible descriptor"
                                            .to_string())
                                        .into(),
                                    )));
                                }
                            }
                        }
                        Ok(true)
                    }
                    crate::object_internal_ops::ProxyTrap::NoTrap {
                        target: fallthrough_target,
                    } => {
                        // Trap missing — fall through to target.
                        vm.define_own_property_value(
                            stack,
                            context,
                            &fallthrough_target,
                            key,
                            descriptor.current(vm),
                        )
                    }
                }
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
            if object::deferred_namespace_target(obj, &self.gc_heap).is_some()
                && !object::deferred_namespace_is_populated(obj, &self.gc_heap)
                && Self::deferred_key_is_symbol_like(key)
                && matches!(
                    self.lookup_own_vm_property_key(obj, key),
                    object::PropertyLookup::Absent
                )
            {
                return Ok(false);
            }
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
                    return Ok(is_compatible_partial_descriptor(
                        &current,
                        &descriptor,
                        &self.gc_heap,
                    ));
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
        let fid = target.as_function().or_else(|| {
            target
                .as_closure(&self.gc_heap)
                .map(|c| c.cached_function_id)
        });
        if let Some(function_id) = fid {
            if let VmPropertyKey::Symbol(sym) = key {
                let owner = target.as_closure(&self.gc_heap);
                let (mut bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                    this.function_user_bag(stack, owner, function_id)
                        .map_err(CommittedValueError::JavaScript)
                })?;
                return object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()));
            }
            let Some(k) = key.string_name() else {
                return Ok(false);
            };
            // Materialize a virtual `prototype` into the function's own
            // property bag first, so the redefinition below validates
            // against its real descriptor (writable per the function
            // kind, configurable:false). Without this the lookup returns
            // `None` and the non-configurable invariant check is skipped,
            // wrongly letting `defineProperty(fn, "prototype", {set})` (a
            // data→accessor change) or a `configurable:true` flip succeed.
            // Materializing `prototype` and reading virtual metadata both
            // allocate, so the closure and the descriptor's values are
            // re-read after each step.
            return self.with_handle_scope(|interp, scope| {
                let target_handle = interp.scoped_value(scope, *target);
                let owner_now = |interp: &Self| {
                    interp
                        .escape_scoped(target_handle)
                        .as_closure(&interp.gc_heap)
                };
                let (_, descriptor) = interp.with_scoped_descriptor(descriptor, |interp| {
                    if k == "prototype" {
                        let _ = interp.function_property_get_with_receiver(
                            stack,
                            context,
                            owner_now(interp),
                            function_id,
                            None,
                            "prototype",
                        )?;
                    }
                    Ok(())
                })?;
                let (current, descriptor) =
                    interp.with_scoped_descriptor(descriptor, |interp| {
                        interp
                            .ordinary_function_own_property_descriptor(
                                Some(context),
                                owner_now(interp),
                                function_id,
                                k,
                            )
                            .map_err(CommittedValueError::JavaScript)
                    })?;
                let completed = match current {
                    Some(current) => descriptor.complete_against_current(&current),
                    None => descriptor.complete_for_new_property(),
                };
                interp
                    .ordinary_function_define_own_property(
                        stack,
                        Some(context),
                        owner_now(interp),
                        function_id,
                        k,
                        None,
                        completed,
                    )
                    .map_err(CommittedValueError::JavaScript)
            });
        }
        if let Some(regexp) = target.as_regexp() {
            if key.string_name().is_some_and(|key| key == "lastIndex") {
                let current = object::PropertyDescriptor::data(
                    regexp.last_index_value(&self.gc_heap),
                    regexp.last_index_writable(&self.gc_heap),
                    false,
                    false,
                );
                let completed = descriptor.complete_against_current(&current);
                let Some(updated) =
                    object::validate_descriptor_update(&current, &completed, &self.gc_heap)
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
            let (mut bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                crate::property_dispatch::regexp_ensure_expando_pub(&mut this.gc_heap, &regexp)
                    .map_err(CommittedValueError::JavaScript)
            })?;
            return Ok(if let VmPropertyKey::Symbol(sym) = key {
                object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            } else {
                let k = key
                    .string_name()
                    .expect("non-symbol key has string spelling");
                self.define_own_property_partial(&mut bag, k, descriptor)
                    .map_err(CommittedValueError::JavaScript)?
            });
        }
        if target.is_map()
            || target.is_set()
            || target.is_weak_map()
            || target.is_weak_set()
            || target.is_generator()
        {
            let (mut bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                this.collection_ensure_expando(target)
                    .map_err(CommittedValueError::JavaScript)
            })?;
            return Ok(if let VmPropertyKey::Symbol(sym) = key {
                object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            } else {
                let k = key
                    .string_name()
                    .expect("non-symbol key has string spelling");
                self.define_own_property_partial(&mut bag, k, descriptor)
                    .map_err(CommittedValueError::JavaScript)?
            });
        }
        if let Some(promise) = target.as_promise() {
            // Promise instances are ordinary objects whose user-defined
            // properties (e.g. a shadowing `then` accessor the combinator
            // resolve path observes) live on a lazily-allocated expando.
            let (mut bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                crate::property_dispatch::promise_ensure_expando_pub(&mut this.gc_heap, &promise)
                    .map_err(CommittedValueError::JavaScript)
            })?;
            return Ok(if let VmPropertyKey::Symbol(sym) = key {
                object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            } else {
                let k = key
                    .string_name()
                    .expect("non-symbol key has string spelling");
                self.define_own_property_partial(&mut bag, k, descriptor)
                    .map_err(CommittedValueError::JavaScript)?
            });
        }
        if let Some(dv) = target.as_data_view() {
            // §25.3 — a `DataView` is an ordinary extensible object;
            // `Object.defineProperty(dv, …)` installs onto the expando.
            let (mut bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                crate::property_dispatch::data_view_ensure_expando_pub(&mut this.gc_heap, &dv)
                    .map_err(CommittedValueError::JavaScript)
            })?;
            return Ok(if let VmPropertyKey::Symbol(sym) = key {
                object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            } else {
                let k = key
                    .string_name()
                    .expect("non-symbol key has string spelling");
                self.define_own_property_partial(&mut bag, k, descriptor)
                    .map_err(CommittedValueError::JavaScript)?
            });
        }
        if let Some(t) = target.as_temporal(&self.gc_heap) {
            // Temporal instances are ordinary extensible objects; an
            // own property (commonly an accessor shadowing a prototype
            // getter in the spec's conversion-fast-path tests) lands on
            // the lazy expando bag.
            let (mut bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                crate::property_dispatch::temporal_ensure_expando_pub(&mut this.gc_heap, &t)
                    .map_err(CommittedValueError::JavaScript)
            })?;
            return Ok(if let VmPropertyKey::Symbol(sym) = key {
                object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            } else {
                let k = key
                    .string_name()
                    .expect("non-symbol key has string spelling");
                self.define_own_property_partial(&mut bag, k, descriptor)
                    .map_err(CommittedValueError::JavaScript)?
            });
        }
        if target.is_intl() || target.is_iterator() {
            let (bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                this.ensure_non_gc_exotic_user_props(target)
                    .map_err(CommittedValueError::JavaScript)
            })?;
            let Some(mut bag) = bag else {
                return Ok(false);
            };
            return Ok(if let VmPropertyKey::Symbol(sym) = key {
                object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            } else {
                let k = key
                    .string_name()
                    .expect("non-symbol key has string spelling");
                self.define_own_property_partial(&mut bag, k, descriptor)
                    .map_err(CommittedValueError::JavaScript)?
            });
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
        if let Some(t) = target.as_typed_array(&self.gc_heap) {
            // §10.4.5.3 Integer-Indexed exotic [[DefineOwnProperty]].
            // A canonical numeric index must be an in-bounds, writable,
            // enumerable, configurable data property; any other key is
            // an ordinary define on the typed array's expando bag.
            if let VmPropertyKey::Symbol(sym) = key {
                let (mut bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                    crate::property_dispatch::typed_array_ensure_expando_pub(&mut this.gc_heap, &t)
                        .map_err(CommittedValueError::JavaScript)
                })?;
                return object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()));
            }
            let Some(name) = key.string_name() else {
                return Ok(false);
            };
            if let Some(n) = crate::property_dispatch::canonical_numeric_index_string(name) {
                let Some(idx) =
                    crate::property_dispatch::typed_array_valid_index(&t, &self.gc_heap, n)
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
            let (mut bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                crate::property_dispatch::typed_array_ensure_expando_pub(&mut this.gc_heap, &t)
                    .map_err(CommittedValueError::JavaScript)
            })?;
            return self
                .define_own_property_partial(&mut bag, name, descriptor)
                .map_err(CommittedValueError::JavaScript);
        }
        // ArrayBuffer / SharedArrayBuffer and DataView are ordinary
        // objects (no exotic [[DefineOwnProperty]]); own properties live
        // on a lazily-allocated expando bag, mirroring the set/get path.
        if let Some(b) = target.as_array_buffer() {
            let (mut bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                crate::property_dispatch::array_buffer_ensure_expando_pub(&mut this.gc_heap, &b)
                    .map_err(CommittedValueError::JavaScript)
            })?;
            return match key {
                VmPropertyKey::Symbol(sym) => Ok(object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?),
                _ => match key.string_name() {
                    Some(name) => self
                        .define_own_property_partial(&mut bag, name, descriptor)
                        .map_err(CommittedValueError::JavaScript),
                    None => Ok(false),
                },
            };
        }
        if let Some(dv) = target.as_data_view() {
            let (mut bag, descriptor) = self.with_scoped_descriptor(descriptor, |this| {
                crate::property_dispatch::data_view_ensure_expando_pub(&mut this.gc_heap, &dv)
                    .map_err(CommittedValueError::JavaScript)
            })?;
            return match key {
                VmPropertyKey::Symbol(sym) => Ok(object::define_own_symbol_property_partial(
                    &mut bag,
                    &mut self.gc_heap,
                    *sym,
                    descriptor,
                )
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?),
                _ => match key.string_name() {
                    Some(name) => self
                        .define_own_property_partial(&mut bag, name, descriptor)
                        .map_err(CommittedValueError::JavaScript),
                    None => Ok(false),
                },
            };
        }
        Ok(false)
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
                if !interp.prevent_extensions_value(stack, context, &live)? {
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
                    let key = property_key_value_to_vm_key(interp, &key_value, &interp.gc_heap)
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
                let key = property_key_value_to_vm_key(interp, &key_value, &interp.gc_heap)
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
