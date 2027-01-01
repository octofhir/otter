//! Own-property descriptors, prototypes and extensibility.
//!
//! # Contents
//! - `[[GetOwnProperty]]` at value level and the exotic receivers it forks on.
//! - `[[GetPrototypeOf]]` / `[[IsExtensible]]` value forms.
//! - Expando resolution for collection receivers and the private-element table.
//! - The array-index accessor protector and the prototype shape epoch.
//!
//! # Invariants
//! - Proxy descriptor operations dispatch through their canonical traps.
//!   Captured targets and descriptor fields remain rooted through nested
//!   GetOwnProperty, IsExtensible, and descriptor conversion in spec order.
//! - GetOwnProperty and IsExtensible retain the actual optional source; each
//!   bytecode function resolves its admitted owner without an ambient context.
//!   Deferred evaluation uses the linked module owner when present.
//! - Array descriptors use one indexed/expando reader; an expando is storage
//!   and never the semantic receiver or the extensibility authority.
//!
//! # See also
//! - `super::array_define` owns Array descriptors and publication.
//! - [crate::object] owns ordinary descriptors and their storage.

use crate::activation_stack::ActivationStack;
use crate::native_abi::CommittedValueError;
use crate::{
    ExecutionContext, Interpreter, Value, VmError, VmPropertyKey, abstract_ops, array,
    function_metadata, object, string,
};
use smallvec::SmallVec;

impl Interpreter {
    pub(crate) fn ordinary_get_own_property_descriptor_value(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        target: Value,
        key: &VmPropertyKey,
        hops: usize,
    ) -> Result<Option<object::PropertyDescriptor>, CommittedValueError> {
        if hops >= object::PROTO_CHAIN_HARD_CAP {
            return Ok(None);
        }
        if let Some(obj) = target.as_object() {
            if object::state(obj, &self.gc_heap).is_opaque() {
                // §10.4.6.5 [[GetOwnProperty]] — namespace string keys report
                // `{writable:true, enumerable:true, configurable:false}` data
                // descriptors resolved through the environment; symbol keys
                // fall through to the namespace's own properties.
                if let Some(name) = key.string_name()
                    && let Some(url) = self.namespace_for_lookup(stack, obj, name)?
                {
                    return self
                        .module_namespace_get_binding(&url, name)
                        .map(|value| {
                            value.map(|v| object::PropertyDescriptor::data(v, true, true, false))
                        })
                        .map_err(CommittedValueError::JavaScript);
                }
                if let Some(desc) = self
                    .string_object_exotic_descriptor(obj, key)
                    .map_err(CommittedValueError::JavaScript)?
                {
                    return Ok(Some(desc));
                }
            }
            return Ok(if let Some(key) = key.string_name() {
                object::get_own_descriptor(obj, &self.gc_heap, key)
            } else if let VmPropertyKey::Symbol(sym) = key {
                object::get_own_symbol_descriptor(obj, &self.gc_heap, *sym)
            } else {
                None
            });
        }
        if let Some(proxy) = target.as_proxy() {
            return self.with_handle_scope(|interp, scope| {
                let (target_handle, method) = interp.keyed_proxy_method(
                    stack,
                    context,
                    scope,
                    proxy,
                    "getOwnPropertyDescriptor",
                    key,
                )?;
                let Some((method, key_handle)) = method else {
                    return interp.ordinary_get_own_property_descriptor_value(
                        stack,
                        context,
                        interp.escape_scoped(target_handle),
                        key,
                        hops + 1,
                    );
                };

                let result = interp.call_proxy_method(
                    stack,
                    context,
                    method,
                    &[target_handle, key_handle],
                )?;
                if !result.is_undefined() && !result.is_object_type() {
                    return Err(CommittedValueError::JavaScript(interp.err_type(
                        "Proxy getOwnPropertyDescriptor trap returned non-object descriptor".into(),
                    )));
                }
                let result_handle = interp.scoped_value(scope, result);
                let key = interp.property_key_after_call(key, key_handle)?;
                let target_desc = interp.ordinary_get_own_property_descriptor_value(
                    stack,
                    context,
                    interp.escape_scoped(target_handle),
                    &key,
                    hops + 1,
                )?;
                if interp.escape_scoped(result_handle).is_undefined() {
                    let Some(descriptor) = target_desc.as_ref() else {
                        return Ok(None);
                    };
                    if !descriptor.configurable() {
                        return interp
                            .validate_proxy_get_own_property_descriptor(
                                true,
                                target_desc.as_ref(),
                                None,
                            )
                            .map(|()| None)
                            .map_err(CommittedValueError::JavaScript);
                    }
                }
                let target_desc = target_desc.map(|desc| {
                    super::ScopedDescriptor::new(
                        interp,
                        scope,
                        object::PartialPropertyDescriptor::from_full(&desc),
                    )
                });
                let extensible_target = interp.is_extensible_value(
                    stack,
                    context,
                    &interp.escape_scoped(target_handle),
                )?;
                let descriptor = if interp.escape_scoped(result_handle).is_undefined() {
                    None
                } else {
                    Some(
                        interp
                            .evaluate_to_property_descriptor(
                                stack,
                                context,
                                &interp.escape_scoped(result_handle),
                            )?
                            .complete_for_new_property(),
                    )
                };
                let target_desc =
                    target_desc.map(|desc| desc.current(interp).complete_for_new_property());
                interp
                    .validate_proxy_get_own_property_descriptor(
                        extensible_target,
                        target_desc.as_ref(),
                        descriptor.as_ref(),
                    )
                    .map_err(CommittedValueError::JavaScript)?;
                Ok(descriptor)
            });
        }
        if let Some(value) = target.as_string(&self.gc_heap) {
            return string::exotic::descriptor_for_key(value, key, &mut self.gc_heap)
                .map_err(CommittedValueError::JavaScript);
        }
        if let Some(arr) = target.as_array() {
            return Ok(self.array_own_property_descriptor(arr, key));
        }
        // §10.4.5.1 TypedArray [[GetOwnProperty]] — canonical numeric
        // keys resolve to an element data descriptor (or None when
        // invalid: out-of-bounds / fractional / -0 / detached);
        // everything else reads the expando bag.
        if let Some(t) = target.as_typed_array(&self.gc_heap)
            && let Some(n) = key
                .string_name()
                .and_then(crate::property_dispatch::canonical_numeric_index_string)
        {
            let Some(index) =
                crate::property_dispatch::typed_array_valid_index(&t, &self.gc_heap, n)
            else {
                return Ok(None);
            };
            let value = t
                .get(&mut self.gc_heap, index)
                .map_err(crate::oom_to_vm)
                .map_err(CommittedValueError::JavaScript)?;
            return Ok(Some(object::PropertyDescriptor::data(
                value, true, true, true,
            )));
        }
        if let Some(re) = target.as_regexp()
            && key.string_name() == Some("lastIndex")
        {
            return Ok(Some(object::PropertyDescriptor::data(
                re.last_index_value(&self.gc_heap),
                re.last_index_writable(&self.gc_heap),
                false,
                false,
            )));
        }
        let owner = target.as_closure(&self.gc_heap);
        if let Some(function_id) = target
            .as_function()
            .or_else(|| owner.map(|c| c.cached_function_id))
        {
            if let VmPropertyKey::Symbol(sym) = key {
                let Some(bag) = self.callable_bag_read(owner, function_id) else {
                    return Ok(None);
                };
                return Ok(object::get_own_symbol_descriptor(bag, &self.gc_heap, *sym));
            }
            let key = key
                .string_name()
                .expect("non-symbol key has string spelling");
            let entry = self
                .entry_function(context, function_id)
                .map_err(CommittedValueError::Fatal)?;
            return self
                .ordinary_function_own_property_descriptor(stack, &entry, owner, key)
                .map_err(CommittedValueError::JavaScript);
        }
        if let Some(bound) = target.as_bound_function() {
            let Some(key) = key.string_name() else {
                return Ok(match key {
                    VmPropertyKey::Symbol(sym) => object::get_own_symbol_descriptor(
                        crate::function_metadata::bound_own_properties(&bound, &self.gc_heap),
                        &self.gc_heap,
                        *sym,
                    ),
                    _ => None,
                });
            };
            return Ok(function_metadata::bound_own_property_descriptor(
                &bound,
                &self.gc_heap,
                key,
            ));
        }
        if let Some(native) = target.as_native_function() {
            return Ok(if let VmPropertyKey::Symbol(sym) = key {
                native.own_symbol_property_descriptor(&self.gc_heap, *sym)
            } else {
                let key = key
                    .string_name()
                    .expect("non-symbol key has string spelling");
                native.own_property_descriptor(&self.gc_heap, key)
            });
        }
        if let Some(class) = target.as_class_constructor() {
            if let VmPropertyKey::Symbol(sym) = key {
                return Ok(object::get_own_symbol_descriptor(
                    class.statics(&self.gc_heap),
                    &self.gc_heap,
                    *sym,
                ));
            }
            let key = key
                .string_name()
                .expect("non-symbol key has string spelling");
            if let Some(desc) =
                object::get_own_descriptor(class.statics(&self.gc_heap), &self.gc_heap, key)
            {
                return Ok(Some(desc));
            }
            if key == "prototype" {
                return Ok(Some(object::PropertyDescriptor::data(
                    Value::object(class.prototype(&self.gc_heap)),
                    false,
                    false,
                    false,
                )));
            }
            let ctor = class.ctor(&self.gc_heap);
            if let Some(function_id) = ctor
                .as_function()
                .or_else(|| ctor.as_closure(&self.gc_heap).map(|c| c.cached_function_id))
            {
                let owner = ctor.as_closure(&self.gc_heap);
                let entry = self
                    .entry_function(context, function_id)
                    .map_err(CommittedValueError::Fatal)?;
                return self
                    .ordinary_function_own_property_descriptor(stack, &entry, owner, key)
                    .map_err(CommittedValueError::JavaScript);
            }
            if let Some(native) = ctor.as_native_function() {
                return Ok(native.own_property_descriptor(&self.gc_heap, key));
            }
            if let Some(bound) = ctor.as_bound_function() {
                return Ok(function_metadata::bound_own_property_descriptor(
                    &bound,
                    &self.gc_heap,
                    key,
                ));
            }
        }
        Ok(self.existing_expando(&target).and_then(|bag| match key {
            VmPropertyKey::Symbol(sym) => {
                object::get_own_symbol_descriptor(bag, &self.gc_heap, *sym)
            }
            _ => object::get_own_descriptor(
                bag,
                &self.gc_heap,
                key.string_name().expect("string key"),
            ),
        }))
    }

    pub(crate) fn ordinary_get_prototype_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        value: Value,
        hops: usize,
    ) -> Result<Value, CommittedValueError> {
        if hops >= object::PROTO_CHAIN_HARD_CAP {
            return Ok(Value::null());
        }
        if let Some(proxy) = value.as_proxy() {
            return self.with_handle_scope(|vm, scope| {
                let (target, method) =
                    vm.proxy_method(stack, Some(context), scope, proxy, "getPrototypeOf")?;
                let Some(method) = method else {
                    return vm.ordinary_get_prototype_value(
                        stack,
                        context,
                        vm.escape_scoped(target),
                        hops + 1,
                    );
                };
                let result = vm.call_proxy_method(stack, Some(context), method, &[target])?;
                if !Self::proxy_get_prototype_result_is_object_or_null(&result) {
                    return Err(CommittedValueError::JavaScript(
                        vm.err_type("Proxy getPrototypeOf trap returned non-object".into()),
                    ));
                }
                let result = vm.scoped_value(scope, result);
                if !vm.is_extensible_value(stack, Some(context), &vm.escape_scoped(target))? {
                    let actual = vm.ordinary_get_prototype_value(
                        stack,
                        context,
                        vm.escape_scoped(target),
                        hops + 1,
                    )?;
                    if !abstract_ops::same_value(&vm.escape_scoped(result), &actual, &vm.gc_heap) {
                        return Err(CommittedValueError::JavaScript(vm.err_type(
                            "Proxy getPrototypeOf trap returned incompatible prototype".into(),
                        )));
                    }
                }
                Ok(vm.escape_scoped(result))
            });
        }
        let owner = value.as_closure(&self.gc_heap);
        if let Some(id) = value
            .as_function()
            .or_else(|| owner.map(|c| c.cached_function_id))
        {
            let entry = self
                .entry_function(Some(context), id)
                .map_err(CommittedValueError::Fatal)?;
            return self
                .ordinary_function_parent(owner, id, Some(entry.source()))
                .map_err(CommittedValueError::JavaScript);
        }
        // §B.2.2.1.1 step 1 — ToObject(this value): a primitive
        // receiver reports its wrapper's [[Prototype]] without
        // allocating the wrapper.
        if !value.is_nullish() {
            return self
                .get_prototype_for_op(&value)
                .map_err(CommittedValueError::JavaScript);
        }
        Err(CommittedValueError::JavaScript(VmError::TypeMismatch))
    }

    pub(crate) fn proxy_get_prototype_result_is_object_or_null(value: &Value) -> bool {
        // §10.5.1 step 6: `If handlerProto is not Object and not Null,
        // throw TypeError`. Spec `Object` includes callable / exotic
        // targets, so `is_object_type` is the correct predicate
        // (`is_object_like` only matches `TAG_PTR_OBJECT` and rejects
        // a Function returned by the `getPrototypeOf` trap).
        value.is_null() || value.is_object_type()
    }

    /// §10.5.3 / §10.1.3 — value-level `[[IsExtensible]]`.
    /// Proxies dispatch through the `isExtensible` trap and enforce
    /// the §10.5.3 invariant that the trap result must match the
    /// target's actual extensibility.
    pub(crate) fn is_extensible_value(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        value: &Value,
    ) -> Result<bool, CommittedValueError> {
        if let Some(proxy) = value.as_proxy() {
            return self.with_handle_scope(|interp, scope| {
                let (target_handle, method) =
                    interp.proxy_method(stack, context, scope, proxy, "isExtensible")?;
                let Some(method) = method else {
                    return interp.is_extensible_value(
                        stack,
                        context,
                        &interp.escape_scoped(target_handle),
                    );
                };
                let result = interp.call_proxy_method(stack, context, method, &[target_handle])?;
                let trap = result.to_boolean(&interp.gc_heap);
                let target_ext = interp.is_extensible_value(
                    stack,
                    context,
                    &interp.escape_scoped(target_handle),
                )?;
                if trap != target_ext {
                    return Err(CommittedValueError::JavaScript(interp.err_type(
                        "Proxy isExtensible trap returned value inconsistent with target".into(),
                    )));
                }
                Ok(trap)
            });
        }
        Ok(self.is_extensible_non_proxy(value))
    }

    /// The `[[IsExtensible]]` family dispatch for every receiver kind except
    /// Proxy, whose trap needs a reentrant call.
    ///
    /// Prototype mutation also uses this check after ruling out Proxy.
    #[must_use]
    pub(crate) fn is_extensible_non_proxy(&self, value: &Value) -> bool {
        if let Some(obj) = value.as_object() {
            return object::is_extensible(obj, &self.gc_heap);
        }
        if let Some(t) = value.as_typed_array(&self.gc_heap) {
            return t
                .expando(&self.gc_heap)
                .is_none_or(|bag| object::is_extensible(bag, &self.gc_heap));
        }
        if let Some(arr) = value.as_array() {
            return array::is_extensible(arr, &self.gc_heap);
        }
        if let Some(native) = value.as_native_function() {
            return native.is_extensible(&self.gc_heap);
        }
        if let Some(bound) = value.as_bound_function() {
            let bag = crate::function_metadata::bound_own_properties(&bound, &self.gc_heap);
            return object::is_extensible(bag, &self.gc_heap);
        }
        if let Some(class) = value.as_class_constructor() {
            return object::is_extensible(class.statics(&self.gc_heap), &self.gc_heap);
        }
        let owner = value.as_closure(&self.gc_heap);
        let fid = value
            .as_function()
            .or_else(|| owner.map(|c| c.cached_function_id));
        if let Some(function_id) = fid {
            return self.ordinary_function_is_extensible(owner, function_id);
        }
        if let Some(regexp) = value.as_regexp() {
            return regexp.is_extensible(&self.gc_heap);
        }
        if let Some(bag) = self.collection_expando(value) {
            return object::is_extensible(bag, &self.gc_heap);
        }
        if let Some(promise) = value.as_promise()
            && let Some(bag) = promise.expando(&self.gc_heap)
        {
            return object::is_extensible(bag, &self.gc_heap);
        }
        // Per §10.1.3 every other ordinary heap value is extensible
        // by default.
        true
    }

    /// Read the lazily-allocated expando bag carrying user-defined
    /// own properties on a Map, Set, or Generator instance, if one has
    /// been materialised. Returns `None` for other values or instances
    /// that have never had a property written.
    pub(crate) fn collection_expando(&self, value: &Value) -> Option<object::JsObject> {
        if let Some(m) = value.as_map() {
            return crate::collections::map_expando(m, &self.gc_heap);
        }
        if let Some(s) = value.as_set() {
            return crate::collections::set_expando(s, &self.gc_heap);
        }
        if let Some(m) = value.as_weak_map() {
            return crate::collections::weak_map_expando(m, &self.gc_heap);
        }
        if let Some(ws) = value.as_weak_set() {
            return crate::collections::weak_set_expando(ws, &self.gc_heap);
        }
        if let Some(g) = value.as_generator() {
            return g.expando(&self.gc_heap);
        }
        None
    }

    /// The bag holding the ordinary own properties of an object kept in a
    /// heap kind of its own (a collection, a promise, a buffer, a view, a
    /// regular expression, a typed array, a Temporal value), if one was ever
    /// made. `None` for such an object with no own properties yet, and for
    /// any other value.
    pub(crate) fn existing_expando(&self, value: &Value) -> Option<object::JsObject> {
        if let Some(bag) = self.collection_expando(value) {
            return Some(bag);
        }
        if let Some(promise) = value.as_promise() {
            return promise.expando(&self.gc_heap);
        }
        if let Some(buffer) = value.as_array_buffer() {
            return buffer.expando(&self.gc_heap);
        }
        if let Some(view) = value.as_data_view() {
            return view.expando(&self.gc_heap);
        }
        if let Some(regexp) = value.as_regexp() {
            return regexp.expando(&self.gc_heap);
        }
        if let Some(typed) = value.as_typed_array(&self.gc_heap) {
            return typed.expando(&self.gc_heap);
        }
        if let Some(temporal) = value.as_temporal(&self.gc_heap) {
            return temporal.expando(&self.gc_heap);
        }
        // Intl service objects and iterators trace their own bags.
        self.non_gc_exotic_user_props(value)
    }

    /// Materialise (or fetch) the expando bag for a Map, Set, or
    /// Generator so a user-defined own property can be stored on it.
    /// Caller must have already established the receiver kind.
    pub(crate) fn collection_ensure_expando(
        &mut self,
        value: &Value,
    ) -> Result<object::JsObject, VmError> {
        if let Some(m) = value.as_map() {
            return crate::property_dispatch::map_ensure_expando_pub(&mut self.gc_heap, m);
        }
        if let Some(s) = value.as_set() {
            return crate::property_dispatch::set_ensure_expando_pub(&mut self.gc_heap, s);
        }
        if let Some(m) = value.as_weak_map() {
            return crate::property_dispatch::weak_map_ensure_expando_pub(&mut self.gc_heap, m);
        }
        if let Some(ws) = value.as_weak_set() {
            return crate::property_dispatch::weak_set_ensure_expando_pub(&mut self.gc_heap, ws);
        }
        if let Some(g) = value.as_generator() {
            return crate::property_dispatch::generator_ensure_expando_pub(&mut self.gc_heap, &g);
        }
        Err(self.err_type(("collection_ensure_expando on non-collection value".to_string()).into()))
    }

    /// Scan a proxy's [[PrivateElements]] bag for `sym`.
    pub(crate) fn proxy_private_find(
        &self,
        proxy: &crate::proxy::JsProxy,
        sym: crate::symbol::JsSymbol,
    ) -> Option<Value> {
        proxy.private_value(&self.gc_heap, sym.handle())
    }

    /// §7.3.31 / §7.3.32 private-element resolution. Walks the
    /// receiver's own properties first (instance fields live there),
    /// then the prototype chain (methods and accessors are installed
    /// on the class prototype / statics object), looking for the
    /// class-evaluation private-name symbol. Returns the holder and
    /// its descriptor, or `None` when the brand check fails.
    pub(crate) fn private_element_lookup(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: &Value,
        sym: crate::symbol::JsSymbol,
    ) -> Result<Option<(Value, object::PropertyDescriptor)>, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let receiver_handle = interp.scoped_value(scope, *receiver);
            let receiver = interp.escape_scoped(receiver_handle);
            // §6.2.12 — a Proxy carries its own [[PrivateElements]];
            // private names never consult traps or the target/prototype
            // chain.
            if sym.is_private_name()
                && let Some(p) = receiver.as_proxy()
            {
                if let Some(value) = interp.proxy_private_find(&p, sym) {
                    return Ok(Some((
                        interp.escape_scoped(receiver_handle),
                        object::PropertyDescriptor {
                            kind: object::DescriptorKind::Data { value },
                            flags: object::PropertyFlags::new(true, false, false),
                        },
                    )));
                }
                // Brand entries are copied out under a non-allocating heap
                // borrow, then immediately parked as handles before any
                // descriptor lookup can allocate or invoke user code.
                let brand_protos: SmallVec<[Value; 4]> =
                    p.private_brands(&interp.gc_heap).collect();
                let brand_protos: SmallVec<[_; 4]> = brand_protos
                    .into_iter()
                    .map(|proto| interp.scoped_value(scope, proto))
                    .collect();
                let key = VmPropertyKey::Symbol(sym);
                // The chain grows at the head. Resolve brands in insertion order.
                for proto in brand_protos.into_iter().rev() {
                    let proto_value = interp.escape_scoped(proto);
                    if let Some(desc) = interp.ordinary_get_own_property_descriptor_value(
                        stack,
                        Some(context),
                        proto_value,
                        &key,
                        0,
                    )? {
                        return Ok(Some((interp.escape_scoped(proto), desc)));
                    }
                }
                return Ok(None);
            }

            let key = VmPropertyKey::Symbol(sym);
            let current_handle = interp.scoped_value(scope, receiver);
            let mut hops = 0;
            loop {
                let current = interp.escape_scoped(current_handle);
                if let Some(desc) = interp.ordinary_get_own_property_descriptor_value(
                    stack,
                    Some(context),
                    current,
                    &key,
                    0,
                )? {
                    return Ok(Some((interp.escape_scoped(current_handle), desc)));
                }
                if hops >= object::PROTO_CHAIN_HARD_CAP {
                    break;
                }
                let current = interp.escape_scoped(current_handle);
                // §7.3.30 — private elements never inherit across a class
                // boundary: a subclass constructor does not see the parent
                // constructor's static privates.
                if current.is_class_constructor() {
                    break;
                }
                let proto = interp.ordinary_get_prototype_value(stack, context, current, hops)?;
                if !proto.is_object() && !proto.is_object_type() {
                    break;
                }
                interp.set_scoped(current_handle, proto);
                hops += 1;
            }

            // Constructor-return override: a branded plain object whose
            // [[Prototype]] chain misses the method holder still resolves
            // private methods through its brand entries.
            let receiver = interp.escape_scoped(receiver_handle);
            if sym.is_private_name()
                && let Some(obj) = receiver.as_object()
            {
                let brand_protos: Vec<Value> =
                    crate::object::with_properties(obj, &interp.gc_heap, |props| {
                        props
                            .symbol_keys()
                            .filter(|k| k.is_private_name())
                            .filter_map(|k| crate::object::get_symbol(obj, &interp.gc_heap, k))
                            .filter(|v| v.is_object())
                            .collect()
                    });
                let brand_protos: Vec<_> = brand_protos
                    .into_iter()
                    .map(|proto| interp.scoped_value(scope, proto))
                    .collect();
                for proto in brand_protos {
                    let proto_value = interp.escape_scoped(proto);
                    if proto_value == interp.escape_scoped(receiver_handle) {
                        continue;
                    }
                    if let Some(desc) = interp.ordinary_get_own_property_descriptor_value(
                        stack,
                        Some(context),
                        proto_value,
                        &key,
                        0,
                    )? {
                        return Ok(Some((interp.escape_scoped(proto), desc)));
                    }
                }
            }
            Ok(None)
        })
    }

    /// `true` when `target` is on the chain a typed view of a realm's own
    /// kind prototype resolves `length` through: a kind's `%XArray.prototype%`
    /// or the `%TypedArray.prototype%` they inherit from.
    pub(crate) fn is_realm_typed_array_length_prototype(&self, target: Value) -> bool {
        use crate::realm_intrinsics::Intrinsic;
        let Some(object) = target.as_object() else {
            return false;
        };
        let holds = |intrinsics: &crate::realm_intrinsics::RealmIntrinsics| {
            let first = Intrinsic::typed_array_prototype(crate::binary::TypedArrayKind::Int8);
            Intrinsic::ALL[first as usize..].iter().any(|&slot| {
                intrinsics.get(slot).is_some_and(|prototype| {
                    prototype == object
                        || object::prototype(prototype, &self.gc_heap) == Some(object)
                })
            })
        };
        holds(self.realm_intrinsics())
            || self
                .parked_realms()
                .iter()
                .any(|realm| holds(&realm.cached.intrinsics))
    }

    /// Forget the memoized `ArraySpeciesCreate` default when a mutation of
    /// the key on `target` may change it: `constructor` of any realm's
    /// `%Array.prototype%`, or a symbol key (`name` is `None`) of any realm's
    /// `%Array%`.
    pub(crate) fn observe_array_species_key(&self, target: Value, name: Option<&str>) {
        let mut realms = std::iter::once(self.realm_intrinsics()).chain(
            self.parked_realms()
                .iter()
                .map(|realm| &realm.cached.intrinsics),
        );
        let affects = match name {
            Some("constructor") => target.as_object().is_some_and(|object| {
                realms.any(|intrinsics| intrinsics.array_prototype() == Some(object))
            }),
            Some(_) => false,
            None => {
                target.as_native_function().is_some()
                    && realms.any(|intrinsics| {
                        intrinsics
                            .callable(crate::IntrinsicCallKind::Array)
                            .is_some_and(|array| Value::native_function(array) == target)
                    })
            }
        };
        if affects {
            self.array_species_default
                .set(crate::array_prototype::ArraySpeciesState::Unknown);
        }
    }

    /// `true` when `target` is a realm prototype that an ordinary dense array
    /// inherits from, so an indexed property defined on it becomes visible
    /// through that array's holes.
    pub(crate) fn is_realm_element_prototype(&self, target: Value) -> bool {
        let Some(object) = target.as_object() else {
            return false;
        };
        [
            self.realm_intrinsics().array_prototype(),
            self.realm_intrinsics().object_prototype(),
        ]
        .into_iter()
        .flatten()
        .any(|prototype| prototype == object)
            || self.parked_realms().iter().any(|realm| {
                [
                    realm.cached.intrinsics.array_prototype(),
                    realm.cached.intrinsics.object_prototype(),
                ]
                .into_iter()
                .flatten()
                .any(|prototype| prototype == object)
            })
    }

    /// Flip the existing array-index accessor protector latch and publish its
    /// sole epoch transition. Redundant observations are strict no-ops.
    pub(crate) fn activate_array_index_accessor_protector(&mut self) {
        if self.array_index_accessor_protector {
            return;
        }
        self.array_index_accessor_protector = true;
        self.array_index_accessor_protector_epoch = self
            .array_index_accessor_protector_epoch
            .checked_add(1)
            .expect("array-index accessor protector epoch exhausted");
        let affected = self.jit_code_registry.invalidate_dependents(
            crate::native_abi::CodeDependencyKind::Protector,
            crate::native_abi::ARRAY_INDEX_ACCESSOR_PROTECTOR_IDENTITY,
            self.array_index_accessor_protector_epoch,
        );
        self.discard_invalidated_jit_state(&affected);
    }
}
