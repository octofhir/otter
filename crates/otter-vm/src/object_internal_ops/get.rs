//! `[[Get]]` and `[[HasProperty]]`.
//!
//! # Contents
//! - Iterative prototype lookup with separate synchronous and bytecode completion.
//! - Bag-backed exotics share own descriptor lookup and prototype continuation.
//! - Callable metadata, legacy sloppy accessors and bound prototype lookup.
//!
//! # Invariants
//! - Only the base changes during traversal. The receiver remains in one
//!   root until completion. A proxy roots its own operands before reentry.
//! - Symbol identities are allocated in old space. No lookup uses a cached
//!   symbol description across an allocation. Strings and atom spellings are stable.
//! - Actual completed trap/getter failures preserve terminal disposition through
//!   `CommittedValueError`. Local property/allocation errors remain JavaScript;
//!   neither path replays the lookup or projects an already final failure.
//! - Get and Has take the actual optional source owner. Native-only lookup
//!   invents no context; bytecode callbacks/functions resolve their own admitted
//!   FunctionID, while deferred namespace evaluation requires a real source.
//! - Array expando misses continue through the actual Array prototype with
//!   the original receiver; bag storage never supplies a prototype or receiver.
//! - Ordinary shapes answer own slots without touching host or String-wrapper
//!   state. Host namespaces and String wrappers carry the opaque lookup bit.
//!   A confirmed ordinary own string property answers `in` without rooting
//!   operands or walking the prototype chain.
//! - Proxy Has retains its target and property key before trap lookup; false
//!   results validate the captured target after reentry or revocation.
//!
//! # See also
//! - `super::array_define` owns Array own descriptors.
//! - `super::descriptors` owns prototypes and extensibility.

use super::*;
use crate::activation_stack::ActivationStack;
use crate::native_abi::CommittedValueError;
use crate::{
    ExecutionContext, Interpreter, LoadHit, Local, Value, VmError, VmPropertyKey, abstract_ops,
    descriptor_value, object,
};
use std::ops::ControlFlow::{self, Break, Continue};

impl Interpreter {
    /// Resolve a read without invoking its final getter. Only the lookup
    /// base advances. The receiver remains in its caller's original slot.
    pub(crate) fn resolve_get(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        mut base: Value,
        hops: usize,
        receiver: Local<'_>,
        key: &VmPropertyKey<'_>,
    ) -> Result<LoadHit, CommittedValueError> {
        use CommittedValueError::{Fatal, JavaScript};
        use LoadHit::Value as Found;
        for hops in hops..object::PROTO_CHAIN_HARD_CAP {
            if let Some(obj) = base.as_object() {
                if object::state(obj, &self.gc_heap).is_opaque() {
                    if let Some(name) = key.string_name()
                        && let Some(url) = self.namespace_for_lookup(stack, obj, name)?
                    {
                        return self
                            .module_namespace_get_binding(&url, name)
                            .map(|v| Found(v.unwrap_or_else(Value::undefined)))
                            .map_err(JavaScript);
                    }
                    if let Some(value) = self
                        .string_object_exotic_get(obj, key)
                        .map_err(JavaScript)?
                    {
                        return Ok(Found(value));
                    }
                }
                if let Some(hit) = self.own_get_outcome(obj, key) {
                    return Ok(hit);
                }
                let Some(parent) = object::prototype_value(obj, &self.gc_heap) else {
                    break;
                };
                base = parent;
                continue;
            }
            if let Some(proxy) = base.as_proxy() {
                match self.proxy_get(stack, context, proxy, receiver, key, hops)? {
                    Break(value) => return Ok(Found(value)),
                    Continue(target) => {
                        base = target;
                        continue;
                    }
                }
            }
            if let Some(array) = base.as_array() {
                if let Some(own) = self.array_own_property_descriptor(array, key) {
                    return Ok(own.into());
                }
                base = self.array_prototype_value(array);
            } else if let Some(view) = base.as_typed_array(&self.gc_heap) {
                // Integer-indexed misses are terminal. All other keys,
                // including inherited accessors, follow the real prototype.
                if let Some(n) = key
                    .string_name()
                    .and_then(crate::property_dispatch::canonical_numeric_index_string)
                {
                    return self
                        .load_typed_element(
                            view,
                            crate::property_dispatch::typed_array_integer_index(n),
                        )
                        .map(Found);
                }
                if let Some(bag) = view.expando(&self.gc_heap)
                    && let Some(hit) = self.own_get_outcome(bag, key)
                {
                    return Ok(hit);
                }
                base = self.get_prototype_for_op(&base).map_err(JavaScript)?;
            } else if base.is_function() || base.is_closure() {
                let owner = base.as_closure(&self.gc_heap);
                let id = base
                    .as_function()
                    .or_else(|| owner.map(|c| c.cached_function_id))
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                let source = self.function_context(context, id).map_err(Fatal)?;
                if let Some(name) = key.string_name() {
                    if name == "prototype" && source.function_has_prototype_property(id) {
                        return self
                            .materialized_function_prototype(stack, &source, owner, id)
                            .map(|(value, _)| Found(value))
                            .map_err(JavaScript);
                    }
                    // Metadata can allocate only on a hit. Never use the
                    // pre-allocation callable again on that branch.
                    if let Some(own) = self
                        .ordinary_function_own_property_descriptor(Some(&source), owner, id, name)
                        .map_err(JavaScript)?
                    {
                        return Ok(own.into());
                    }
                    if hops == 0
                        && crate::is_restricted_function_property(name)
                        && let Some(value) = self
                            .legacy_restricted_property(stack, &source, base, name)
                            .map_err(JavaScript)?
                    {
                        return Ok(Found(value));
                    }
                } else if let Some(bag) = self.callable_bag_read(owner, id)
                    && let Some(hit) = self.own_get_outcome(bag, key)
                {
                    return Ok(hit);
                }
                base = self
                    .ordinary_function_prototype_override(owner, id)
                    .or_else(|| {
                        self.function_kind_prototype_for(&source, id)
                            .map(Value::object)
                    })
                    .or_else(|| {
                        self.realm_intrinsics()
                            .function_prototype()
                            .map(Value::object)
                    })
                    .unwrap_or_else(Value::null);
            } else if hops == 0
                && let Some(t) = base.as_temporal(&self.gc_heap)
                && let Some(name) = key.string_name()
                && abstract_ops::same_value(&base, &self.escape_scoped(receiver), &self.gc_heap)
            {
                if let Some(bag) = t.expando(&self.gc_heap)
                    && let Some(hit) = self.own_get_outcome(bag, key)
                {
                    return Ok(hit);
                }
                let value = crate::temporal::load_property(t, &mut self.gc_heap, name);
                if !value.is_undefined() {
                    return Ok(Found(value));
                }
                base = self
                    .get_prototype_for_op(&self.escape_scoped(receiver))
                    .map_err(JavaScript)?;
            } else if base.is_nullish() || base.is_hole() {
                return Err(JavaScript(
                    self.nullish_read_error(&base, key.string_name()),
                ));
            } else if !base.is_object_type() {
                if let Some(string) = base.as_string(&self.gc_heap)
                    && let Some(name) = key.string_name()
                    && let Some(value) = self.string_own_value(string, name)?
                {
                    return Ok(Found(value));
                }
                let Some(proto) = self.primitive_prototype(base).map_err(JavaScript)? else {
                    break;
                };
                base = Value::object(proto);
            } else {
                // Class metadata and host-backed properties can allocate.
                // Only a miss needs the base again, for [[GetPrototypeOf]].
                let own = self
                    .ordinary_get_own_property_descriptor_value(stack, context, base, key, hops)?;
                if let Some(own) = own {
                    return Ok(own.into());
                }
                base = self.get_prototype_for_op(&base).map_err(JavaScript)?;
            }
            if base.is_nullish() {
                break;
            }
        }
        Ok(Found(Value::undefined()))
    }

    /// A missing trap forwards the captured target, even if looking up
    /// the trap revoked the proxy. No Rust reference outlives a call.
    fn proxy_get(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        proxy: crate::proxy::JsProxy,
        receiver: Local<'_>,
        key: &VmPropertyKey<'_>,
        hops: usize,
    ) -> Result<ControlFlow<Value, Value>, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let (target, method) =
                vm.keyed_proxy_method(stack, context, scope, proxy, "get", key)?;
            let Some((method, key_handle)) = method else {
                return Ok(Continue(vm.escape_scoped(target)));
            };

            let value =
                vm.call_proxy_method(stack, context, method, &[target, key_handle, receiver])?;
            let value = vm.scoped_value(scope, value);
            let key = vm.property_key_after_call(key, key_handle)?;
            let descriptor = vm.ordinary_get_own_property_descriptor_value(
                stack,
                context,
                vm.escape_scoped(target),
                &key,
                hops + 1,
            )?;
            let value = vm.escape_scoped(value);
            vm.validate_proxy_get_invariants(descriptor.as_ref(), &value)
                .map_err(CommittedValueError::JavaScript)?;
            Ok(Break(value))
        })
    }

    /// A synchronous operation that already owns its receiver root.
    pub(crate) fn get_scoped(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        receiver: Local<'_>,
        key: &VmPropertyKey<'_>,
    ) -> Result<Value, CommittedValueError> {
        let outcome = self.resolve_get(
            stack,
            context,
            self.escape_scoped(receiver),
            0,
            receiver,
            key,
        )?;
        self.complete_get_sync(stack, context, receiver, outcome)
    }

    /// Get with the lookup target itself as receiver.
    pub(crate) fn get_value(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        receiver: Value,
        key: &VmPropertyKey<'_>,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, receiver);
            vm.get_scoped(stack, context, receiver, key)
        })
    }

    /// Resolve and complete [[Get]] under one receiver root.
    pub(crate) fn get_with_receiver(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        base: Value,
        receiver: Value,
        key: &VmPropertyKey<'_>,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let owner = vm.scoped_value(scope, receiver);
            let outcome = vm.resolve_get(stack, context, base, 0, owner, key)?;
            vm.complete_get_sync(stack, context, owner, outcome)
        })
    }

    /// Consume a resolved read on behalf of a synchronous VM caller.
    pub(crate) fn complete_get_sync(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        owner: crate::Local<'_>,
        outcome: LoadHit,
    ) -> Result<Value, CommittedValueError> {
        match outcome {
            LoadHit::Value(value) => Ok(value),
            LoadHit::Getter(getter) => {
                let receiver = self.escape_scoped(owner);
                self.run_callable_sync_rooted(stack, context, &getter, receiver, SmallVec::new())
                    .map_err(CommittedValueError::completed_call)
            }
        }
    }

    /// A setter-only descriptor shadows the prototype just like a data slot.
    pub(crate) fn own_get_outcome(
        &self,
        bag: crate::JsObject,
        key: &VmPropertyKey<'_>,
    ) -> Option<LoadHit> {
        LoadHit::from_own(self.lookup_own_vm_property_key(bag, key))
    }

    /// Resolve `Intl.<class_name>.prototype` by walking
    /// `globalThis.Intl.<class_name>.prototype`. Returns `null` when
    /// the namespace or constructor is missing.
    pub(crate) fn intl_kind_prototype_value(&mut self, class_name: &str) -> Value {
        let Some(intl_ns) =
            object::get(self.global_this(), &self.gc_heap, "Intl").and_then(|v| v.as_object())
        else {
            return Value::null();
        };
        let Some(ctor) = object::get(intl_ns, &self.gc_heap, class_name) else {
            return Value::null();
        };
        if let Some(native) = ctor.as_native_function() {
            return match native.own_property_descriptor(&self.gc_heap, "prototype") {
                Some(descriptor) => descriptor_value(&descriptor),
                _ => Value::null(),
            };
        }
        if let Some(obj) = ctor.as_object() {
            return object::get(obj, &self.gc_heap, "prototype").unwrap_or_else(Value::null);
        }
        Value::null()
    }

    pub(crate) fn ordinary_has_property_value(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        base: Value,
        key: &VmPropertyKey,
        hops: usize,
    ) -> Result<bool, CommittedValueError> {
        let mut base = base;
        for hops in hops..object::PROTO_CHAIN_HARD_CAP {
            if let Some(obj) = base.as_object() {
                if object::state(obj, &self.gc_heap).is_opaque() {
                    // Has tests export membership, even in the TDZ.
                    if let Some(name) = key.string_name()
                        && let Some(url) = self.namespace_for_lookup(stack, obj, name)?
                    {
                        return Ok(self.module_namespace_has_export(&url, name));
                    }
                    if let Some(string) = object::string_data(obj, &self.gc_heap)
                        && crate::string::exotic::is_virtual_property(string, key)
                    {
                        return Ok(true);
                    }
                }
                if !matches!(
                    self.lookup_own_vm_property_key(obj, key),
                    object::PropertyLookup::Absent
                ) {
                    return Ok(true);
                }
                let Some(parent) = object::prototype_value(obj, &self.gc_heap) else {
                    break;
                };
                base = parent;
                continue;
            }
            if let Some(proxy) = base.as_proxy() {
                match self.proxy_has(stack, context, proxy, key, hops)? {
                    Break(result) => return Ok(result),
                    Continue(target) => {
                        base = target;
                        continue;
                    }
                }
            }
            if !base.is_object_type() {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            }
            if let Some(view) = base.as_typed_array(&self.gc_heap)
                && let Some(n) = key
                    .string_name()
                    .and_then(crate::property_dispatch::canonical_numeric_index_string)
            {
                return Ok(crate::property_dispatch::typed_array_valid_index(
                    &view,
                    &self.gc_heap,
                    n,
                )
                .is_some());
            }
            // A function owns the prototype slot even before it has a value.
            // Has must not materialize that object or invoke an accessor.
            let owner = base.as_closure(&self.gc_heap);
            if let Some(id) = base
                .as_function()
                .or_else(|| owner.map(|c| c.cached_function_id))
            {
                let source = self
                    .function_context(context, id)
                    .map_err(CommittedValueError::Fatal)?;
                if let Some(name) = key.string_name() {
                    if self
                        .ordinary_function_own_property_descriptor(Some(&source), owner, id, name)
                        .map_err(CommittedValueError::JavaScript)?
                        .is_some()
                    {
                        return Ok(true);
                    }
                } else if let Some(bag) = self.callable_bag_read(owner, id)
                    && !matches!(
                        self.lookup_own_vm_property_key(bag, key),
                        object::PropertyLookup::Absent
                    )
                {
                    return Ok(true);
                }
            } else if self
                .ordinary_get_own_property_descriptor_value(stack, context, base, key, hops)?
                .is_some()
            {
                return Ok(true);
            }
            base = self
                .get_prototype_for_op(&base)
                .map_err(CommittedValueError::JavaScript)?;
            if base.is_nullish() {
                break;
            }
        }
        Ok(false)
    }

    fn proxy_has(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        proxy: crate::proxy::JsProxy,
        key: &VmPropertyKey<'_>,
        hops: usize,
    ) -> Result<ControlFlow<bool, Value>, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let (target, method) =
                vm.keyed_proxy_method(stack, context, scope, proxy, "has", key)?;
            let Some((method, key_handle)) = method else {
                return Ok(Continue(vm.escape_scoped(target)));
            };

            let value = vm.call_proxy_method(stack, context, method, &[target, key_handle])?;
            let result = value.to_boolean(&vm.gc_heap);
            if !result {
                let key = vm.property_key_after_call(key, key_handle)?;
                vm.verify_proxy_absence(
                    stack,
                    context,
                    target,
                    &key,
                    hops + 1,
                    "has trap returned false",
                )?;
            }
            Ok(Break(result))
        })
    }
}

impl LoadHit {
    pub(crate) fn accessor(getter: Option<Value>) -> Self {
        match getter {
            Some(getter) => Self::Getter(getter),
            None => Self::Value(Value::undefined()),
        }
    }

    pub(crate) fn from_own(own: object::PropertyLookup) -> Option<Self> {
        match own {
            object::PropertyLookup::Data { value, .. } => Some(Self::Value(value)),
            object::PropertyLookup::Accessor { getter, .. } => Some(Self::accessor(getter)),
            object::PropertyLookup::Absent => None,
        }
    }
}

impl From<object::PropertyDescriptor> for LoadHit {
    fn from(desc: object::PropertyDescriptor) -> Self {
        match desc.kind {
            object::DescriptorKind::Data { value } => Self::Value(value),
            object::DescriptorKind::Accessor { getter, .. } => Self::accessor(getter),
        }
    }
}

/// The expando bag of a byte view, wrapped so the caller can tell "not a
/// byte view" from "a byte view with no expandos".
pub(crate) fn byte_view_expando(
    value: &Value,
    heap: &otter_gc::GcHeap,
) -> Option<Option<crate::object::JsObject>> {
    if let Some(view) = value.as_typed_array(heap) {
        return Some(view.expando(heap));
    }
    value.as_data_view().map(|view| view.expando(heap))
}
