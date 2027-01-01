//! Descriptor conversion and own-key enumeration.
//!
//! # Contents
//! - `ToPropertyDescriptor` evaluation and observable descriptor reads.
//! - `[[OwnPropertyKeys]]`, proxy invariant checks and rooted descriptor visits.
//!
//! # Invariants
//! - Coercion may call user code, so every entry here re-reads its receiver
//!   from a rooted slot after the call rather than caching it across.
//! - ToPropertyDescriptor forwards an actual optional source through the sole
//!   Get/Has owners. Native callbacks require no fabricated dispatch context;
//!   bytecode callbacks resolve their own admitted FunctionID.
//! - Key enumeration evaluates a pending namespace before reading its exports.
//! - The caller owns the key handles from snapshot through the last consumer.
//! - Snapshot names and symbols before allocating key strings. No receiver
//!   or expando is read back after a collecting allocation.
//! - Array keys consist of sorted present indices, length, then the shaped
//!   expando's string and symbol birth order; the expando is never the receiver.
//!
//! # See also
//! - [crate::conversion] selects primitive conversion methods.
//! - [crate::array]: indexed storage and expando attachment.
//! - [crate::object]: ordinary descriptors and property ordering.

use super::*;
use crate::activation_stack::ActivationStack;
use crate::handles::HandleScope;
use crate::native_abi::CommittedValueError;
use crate::{
    ExecutionContext, Interpreter, Local, Value, VmPropertyKey, array, function_metadata, object,
};
use std::collections::HashSet;

impl Interpreter {
    /// §6.2.5.5 ToPropertyDescriptor synchronous helper.
    ///
    /// Reads every spec-named field (`enumerable`, `configurable`,
    /// `value`, `writable`, `get`, `set`) via the full `[[Get]]`
    /// ladder so accessor getters on the source object are invoked
    /// observably and `HasProperty` walks the prototype chain. Native-only
    /// descriptor reads keep None; each bytecode callback resolves its own
    /// source by FunctionID through the canonical callable owner.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-topropertydescriptor>
    pub(crate) fn evaluate_to_property_descriptor(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        attributes: &Value,
    ) -> Result<object::PartialPropertyDescriptor, CommittedValueError> {
        if let Some(obj) = attributes.as_object()
            && let Some(descriptor) = self.descriptor_inputs.read(
                obj,
                &self.gc_heap,
                self.realm_intrinsics().object_prototype(),
            )
        {
            return Ok(descriptor);
        }
        // Step 1 — `Type(Obj) is not Object → throw TypeError`. We
        // gate via the broader "type Object" check that includes
        // proxies / exotic value kinds.
        if !attributes.is_object_type() {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("ToPropertyDescriptor argument must be an Object".to_string()).into(),
            )));
        }

        self.with_handle_scope(|interp, scope| {
            let attributes = interp.scoped_value(scope, *attributes);
            let read_field = |interp: &mut Self,
                              stack: &mut ActivationStack,
                              name: &str|
             -> Result<Option<Value>, CommittedValueError> {
                let key = VmPropertyKey::String(name);
                let current = interp.escape_scoped(attributes);
                if !interp.ordinary_has_property_value(stack, context, current, &key, 0)? {
                    return Ok(None);
                }
                interp
                    .get_scoped(stack, context, attributes, &key)
                    .map(Some)
            };

            let enumerable =
                read_field(interp, stack, "enumerable")?.map(|v| v.to_boolean(&interp.gc_heap));
            let configurable =
                read_field(interp, stack, "configurable")?.map(|v| v.to_boolean(&interp.gc_heap));
            let value = read_field(interp, stack, "value")?.map(|v| interp.scoped_value(scope, v));
            let writable =
                read_field(interp, stack, "writable")?.map(|v| v.to_boolean(&interp.gc_heap));
            let get = read_field(interp, stack, "get")?.map(|v| interp.scoped_value(scope, v));
            if let Some(get) = get {
                let current = interp.escape_scoped(get);
                if !current.is_undefined() && !interp.is_callable_runtime(&current) {
                    return Err(CommittedValueError::JavaScript(interp.err_type(
                        ("Property descriptor `get` is not callable".to_string()).into(),
                    )));
                }
            }
            let set = read_field(interp, stack, "set")?.map(|v| interp.scoped_value(scope, v));
            if let Some(set) = set {
                let current = interp.escape_scoped(set);
                if !current.is_undefined() && !interp.is_callable_runtime(&current) {
                    return Err(CommittedValueError::JavaScript(interp.err_type(
                        ("Property descriptor `set` is not callable".to_string()).into(),
                    )));
                }
            }

            let descriptor = object::PartialPropertyDescriptor {
                value: value.map(|value| interp.escape_scoped(value)),
                writable,
                get: get.map(|get| interp.escape_scoped(get)),
                set: set.map(|set| interp.escape_scoped(set)),
                enumerable,
                configurable,
            };
            if descriptor.is_accessor() && descriptor.is_data() {
                return Err(CommittedValueError::JavaScript(interp.err_type(
                    ("Property descriptor mixes accessor + data fields".to_string()).into(),
                )));
            }
            Ok(descriptor)
        })
    }

    /// Collect native names and public symbols before any collecting allocation.
    fn bag_keys(&self, bag: Option<object::JsObject>) -> (Vec<String>, Vec<Value>) {
        let Some(bag) = bag else {
            return Default::default();
        };
        let names = object::with_properties(bag, &self.gc_heap, |p| {
            p.keys().map(str::to_owned).collect()
        });
        (names, object::own_symbol_key_values(bag, &self.gc_heap))
    }

    /// Root the symbols once and each new string once. No prefix needs to be
    /// copied back while the next key is allocated.
    fn materialize_own_keys<'s>(
        &mut self,
        scope: &'s HandleScope,
        names: impl IntoIterator<Item = String>,
        symbols: Vec<Value>,
    ) -> Result<Vec<Local<'s>>, CommittedValueError> {
        let symbols = self.scoped_values(scope, &symbols);
        let names = names.into_iter();
        let mut keys = Vec::with_capacity(names.size_hint().0.saturating_add(symbols.len()));
        for name in names {
            keys.push(
                self.scoped_key_string(scope, &name)
                    .map_err(CommittedValueError::JavaScript)?,
            );
        }
        keys.extend(symbols);
        Ok(keys)
    }

    /// Enumerable own string names for JSON, modules and Object.keys. Only
    /// receivers with observable or virtual descriptors require a live visit.
    pub(crate) fn enumerable_own_string_keys(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
    ) -> Result<Vec<String>, CommittedValueError> {
        let mut names = Vec::new();
        let bag = if let Some(obj) = target.as_object() {
            if let Some((url, deferred)) = object::module_namespace(obj, &self.gc_heap) {
                if deferred {
                    self.evaluate_deferred_namespace(stack, &url)?;
                }
                let exports = self.module_namespace_export_names(&url, deferred);
                // Reading a descriptor must expose uninitialized bindings.
                for name in &exports {
                    self.module_namespace_get_binding(&url, name)
                        .map_err(CommittedValueError::JavaScript)?;
                }
                return Ok(exports);
            }
            if let Some(text) = object::string_data(obj, &self.gc_heap) {
                names.extend((0..text.len()).map(|i| i.to_string()));
            }
            Some(obj)
        } else if let Some(array) = target.as_array() {
            // own_indices includes accessors, skips holes and returns indices
            // in numeric order. Enumeration never needs to read element values.
            names.extend(
                array::own_indices(array, &self.gc_heap)
                    .into_iter()
                    .filter(|&i| {
                        array::get_index_flags(array, &self.gc_heap, i)
                            .is_none_or(|flags| flags.enumerable())
                    })
                    .map(|i| i.to_string()),
            );
            array::expando_object(array, &self.gc_heap)
        } else if let Some(typed) = target.as_typed_array(&self.gc_heap) {
            if !typed.buffer(&self.gc_heap).is_detached(&self.gc_heap) {
                names.extend((0..typed.length(&self.gc_heap)).map(|i| i.to_string()));
            }
            typed.expando(&self.gc_heap)
        } else if let Some(native) = target.as_native_function() {
            return Ok(native.enumerable_own_property_keys(&self.gc_heap));
        } else if let Some(bound) = target.as_bound_function() {
            return Ok(function_metadata::bound_enumerable_own_property_keys(
                &bound,
                &self.gc_heap,
            ));
        } else if target.is_proxy()
            || target.as_class_constructor().is_some()
            || target.as_function().is_some()
            || target.as_closure(&self.gc_heap).is_some()
        {
            self.with_handle_scope(|vm, scope| {
                let holder = vm.scoped_value(scope, target);
                vm.visit_own_descriptors(
                    scope,
                    context,
                    stack,
                    holder,
                    |_, key| key.string_name().is_some(),
                    |_, _, _, key, desc| {
                        if desc.enumerable()
                            && let VmPropertyKey::OwnedString(name) = key
                        {
                            names.push(name);
                        }
                        Ok(())
                    },
                )
            })?;
            None
        } else {
            self.existing_expando(&target)
        };
        if let Some(bag) = bag {
            object::with_properties(bag, &self.gc_heap, |p| {
                names.extend(p.enumerable_keys().map(str::to_owned));
            });
        }
        Ok(names)
    }

    /// One OwnPropertyKeys snapshot is rooted before the first trap. The
    /// filter runs before GetOwnProperty, including for rest exclusions.
    /// Visitors can retain the key handle through a later definition phase.
    pub(crate) fn visit_own_descriptors<'s>(
        &mut self,
        scope: &'s HandleScope,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        target: Local<'_>,
        include: impl Fn(&Self, &VmPropertyKey<'_>) -> bool,
        mut visit: impl FnMut(
            &mut Self,
            &mut ActivationStack,
            Local<'s>,
            VmPropertyKey<'static>,
            object::PropertyDescriptor,
        ) -> Result<(), CommittedValueError>,
    ) -> Result<(), CommittedValueError> {
        let source = self.escape_scoped(target);
        if !source.is_object_type() {
            return Ok(());
        }
        for handle in self.scoped_own_keys(scope, stack, context, source)? {
            let mut property = property_key_from_value(&self.escape_scoped(handle), self.gc_heap())
                .map_err(CommittedValueError::Fatal)?;
            if !include(self, &property) {
                continue;
            }
            let Some(desc) = self.ordinary_get_own_property_descriptor_value(
                stack,
                Some(context),
                self.escape_scoped(target),
                &property,
                0,
            )?
            else {
                continue;
            };
            if matches!(property, VmPropertyKey::Symbol(_)) {
                property = property_key_from_value(&self.escape_scoped(handle), self.gc_heap())
                    .map_err(CommittedValueError::Fatal)?;
            }
            visit(self, stack, handle, property, desc)?;
        }
        Ok(())
    }

    /// Read an enumerable entry using the original receiver. A descriptor
    /// trap can move both the receiver and a symbol key before Get.
    pub(crate) fn own_enumerable_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        source: Local<'_>,
        key: Local<'_>,
    ) -> Result<Option<Value>, CommittedValueError> {
        let property = property_key_from_value(&self.escape_scoped(key), self.gc_heap())
            .map_err(CommittedValueError::Fatal)?;
        let descriptor = self.ordinary_get_own_property_descriptor_value(
            stack,
            Some(context),
            self.escape_scoped(source),
            &property,
            0,
        )?;
        if !descriptor.is_some_and(|d| d.enumerable()) {
            return Ok(None);
        }
        let property = self.property_key_after_call(&property, key)?;
        self.get_scoped(stack, Some(context), source, &property)
            .map(Some)
    }

    /// [[OwnPropertyKeys]] snapshots one receiver directly into the caller's
    /// arena. No raw list crosses a collecting call or needs to be re-rooted.
    pub(crate) fn scoped_own_keys<'s>(
        &mut self,
        scope: &'s HandleScope,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
    ) -> Result<Vec<Local<'s>>, CommittedValueError> {
        if let Some(proxy) = target.as_proxy() {
            let (target, method) =
                self.proxy_method(stack, Some(context), scope, proxy, "ownKeys")?;
            let Some(method) = method else {
                return self.scoped_own_keys(scope, stack, context, self.escape_scoped(target));
            };
            let result = self.call_proxy_method(stack, Some(context), method, &[target])?;
            return self.validate_proxy_own_keys(stack, context, scope, target, result);
        }
        if let Some(obj) = target.as_object() {
            if let Some((url, deferred)) = object::module_namespace(obj, &self.gc_heap) {
                let obj = if deferred {
                    self.with_handle_scope(|vm, scope| {
                        let namespace = vm.scoped_value(scope, target);
                        vm.evaluate_deferred_namespace(stack, &url)?;
                        vm.escape_scoped(namespace)
                            .as_object()
                            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))
                    })?
                } else {
                    obj
                };
                return self.materialize_own_keys(
                    scope,
                    self.module_namespace_export_names(&url, deferred),
                    object::own_symbol_key_values(obj, &self.gc_heap),
                );
            }
            if let Some(text) = object::string_data(obj, &self.gc_heap) {
                let len = text.len();
                let (mut names, symbols) = self.bag_keys(Some(obj));
                // Ordinary indices are already sorted. Virtual character
                // indices precede them and "length" is the first other name.
                names.retain(|key| {
                    key != "length"
                        && object::array_index_property_name(key).is_none_or(|index| index >= len)
                });
                let first_name =
                    names.partition_point(|k| object::array_index_property_name(k).is_some());
                names.insert(first_name, "length".into());
                return self.materialize_own_keys(
                    scope,
                    (0..len).map(|i| i.to_string()).chain(names),
                    symbols,
                );
            }
            if let Some(mut keys) = object::shaped_string_key_values(obj, &self.gc_heap) {
                keys.extend(object::own_symbol_key_values(obj, &self.gc_heap));
                return Ok(self.scoped_values(scope, &keys).collect());
            }
            let (names, symbols) = self.bag_keys(Some(obj));
            return self.materialize_own_keys(scope, names, symbols);
        }
        if let Some(array) = target.as_array() {
            let (names, symbols) = self.bag_keys(array::expando_object(array, &self.gc_heap));
            let indices = array::own_indices(array, &self.gc_heap);
            return self.materialize_own_keys(
                scope,
                indices
                    .into_iter()
                    .map(|i| i.to_string())
                    .chain(std::iter::once("length".into()))
                    .chain(names),
                symbols,
            );
        }
        if let Some(typed) = target.as_typed_array(&self.gc_heap) {
            let len = if typed.buffer(&self.gc_heap).is_detached(&self.gc_heap) {
                0
            } else {
                typed.length(&self.gc_heap)
            };
            let (names, symbols) = self.bag_keys(typed.expando(&self.gc_heap));
            return self.materialize_own_keys(
                scope,
                (0..len).map(|i| i.to_string()).chain(names),
                symbols,
            );
        }

        let closure = target.as_closure(&self.gc_heap);
        let (names, bag) = if let Some(id) = target
            .as_function()
            .or_else(|| closure.map(|c| c.cached_function_id))
        {
            (
                self.ordinary_function_own_property_keys(context, closure, id),
                self.callable_bag_read(closure, id),
            )
        } else if let Some(native) = target.as_native_function() {
            let bag = native.own_properties_bag(&self.gc_heap);
            (
                native.own_property_keys(&self.gc_heap),
                (!bag.is_null()).then_some(bag),
            )
        } else if let Some(bound) = target.as_bound_function() {
            (
                function_metadata::bound_own_property_keys(&bound, &self.gc_heap),
                Some(function_metadata::bound_own_properties(
                    &bound,
                    &self.gc_heap,
                )),
            )
        } else if let Some(class) = target.as_class_constructor() {
            (
                self.class_constructor_own_property_keys(Some(context), class)
                    .map_err(CommittedValueError::JavaScript)?,
                Some(class.statics(&self.gc_heap)),
            )
        } else {
            // Collections, views, iterators, Temporal and Intl use their
            // ordinary expando. RegExp also owns the initial lastIndex.
            let (mut names, symbols) = self.bag_keys(self.existing_expando(&target));
            if target.as_regexp().is_some() {
                let first_name =
                    names.partition_point(|k| object::array_index_property_name(k).is_some());
                names.insert(first_name, "lastIndex".into());
            }
            return self.materialize_own_keys(scope, names, symbols);
        };
        let symbols = bag.map_or_else(Vec::new, |obj| {
            object::own_symbol_key_values(obj, &self.gc_heap)
        });
        self.materialize_own_keys(scope, names, symbols)
    }

    /// §10.5.11 Proxy [[OwnPropertyKeys]]. Index the result during
    /// CreateListFromArrayLike, but defer duplicate errors until its last Get.
    /// A nested proxy must also see every descriptor read before an invariant
    /// error. String spellings and symbol atoms survive those calls.
    fn validate_proxy_own_keys<'s>(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        scope: &'s HandleScope,
        target: Local<'s>,
        result: Value,
    ) -> Result<Vec<Local<'s>>, CommittedValueError> {
        if !result.is_object_type() {
            return Err(CommittedValueError::JavaScript(
                self.err_type("Proxy ownKeys trap result is not an Object".into()),
            ));
        }
        let list = self.scoped_value(scope, result);
        let len = self.get_scoped(stack, Some(context), list, &VmPropertyKey::String("length"))?;
        let len = crate::coerce::to_length_or_throw(self, stack, context, &len)?;
        // length is user-controlled. Grow only as valid elements arrive.
        let mut keys = Vec::new();
        let mut pending = OwnKeySet::default();
        let mut duplicate = false;
        for index in 0..len {
            let key = self.get_scoped(
                stack,
                Some(context),
                list,
                &VmPropertyKey::String(&index.to_string()),
            )?;
            let Some(fresh) = pending.insert(self, key) else {
                return Err(CommittedValueError::JavaScript(self.err_type(
                    "Proxy ownKeys trap result contains a non-property-key entry".into(),
                )));
            };
            duplicate |= !fresh;
            keys.push(self.scoped_value(scope, key));
        }
        if duplicate {
            return Err(CommittedValueError::JavaScript(self.err_type(
                "Proxy ownKeys trap result contains duplicate entries".into(),
            )));
        }

        let extensible =
            self.is_extensible_value(stack, Some(context), &self.escape_scoped(target))?;
        let own = self.scoped_own_keys(scope, stack, context, self.escape_scoped(target))?;
        let mut missing_fixed = false;
        let mut missing = false;
        for handle in own {
            let key = property_key_from_value(&self.escape_scoped(handle), &self.gc_heap)
                .map_err(CommittedValueError::Fatal)?;
            let present = match &key {
                VmPropertyKey::Symbol(symbol) => symbol
                    .minted_atom(&self.gc_heap)
                    .is_some_and(|atom| pending.symbols.remove(&atom)),
                _ => pending
                    .names
                    .remove(key.string_name().expect("non-symbol own key")),
            };
            let desc = self.ordinary_get_own_property_descriptor_value(
                stack,
                Some(context),
                self.escape_scoped(target),
                &key,
                0,
            )?;
            if !present {
                missing = true;
                missing_fixed |= desc.is_some_and(|desc| !desc.configurable());
            }
        }

        let message = if missing_fixed {
            "Proxy ownKeys trap result omits a non-configurable target own key"
        } else if !extensible && missing {
            "Proxy ownKeys trap result omits a target own key while target is non-extensible"
        } else if !extensible && !(pending.names.is_empty() && pending.symbols.is_empty()) {
            "Proxy ownKeys trap result includes extra keys while target is non-extensible"
        } else {
            return Ok(keys);
        };
        Err(CommittedValueError::JavaScript(
            self.err_type(message.into()),
        ))
    }
}

/// Stable key identities across proxy callbacks. Order comes from the
/// snapshot, never from this membership index.
#[derive(Default)]
pub(crate) struct OwnKeySet {
    names: HashSet<String>,
    symbols: HashSet<crate::property_atom::AtomId>,
}

impl OwnKeySet {
    fn insert(&mut self, vm: &mut Interpreter, key: Value) -> Option<bool> {
        if let Some(text) = key.as_string(&vm.gc_heap) {
            Some(self.names.insert(text.to_key_spelling(&vm.gc_heap)))
        } else {
            let sym = key.as_symbol(&vm.gc_heap)?;
            Some(self.symbols.insert(sym.property_atom(&mut vm.gc_heap)))
        }
    }

    /// The compiler supplies canonical keys. No ToPropertyKey, iterator
    /// or indexed getter is permitted while reading its private array.
    pub(crate) fn exclusions(
        vm: &mut Interpreter,
        operand: Value,
    ) -> Result<Self, CommittedValueError> {
        let mut set = Self::default();
        let mut add = |vm: &mut Interpreter, key: Value| {
            if let Some(n) = key.as_number() {
                set.names.insert(n.to_display_string());
            } else {
                set.insert(vm, key)
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
            }
            Ok::<_, CommittedValueError>(())
        };
        if let Some(array) = operand.as_array() {
            for index in 0..array::len(array, &vm.gc_heap) {
                add(vm, array::get(array, &vm.gc_heap, index))?;
            }
        } else if !operand.is_undefined() {
            add(vm, operand)?;
        }
        Ok(set)
    }

    pub(crate) fn contains(&self, vm: &Interpreter, key: &VmPropertyKey<'_>) -> bool {
        match key {
            VmPropertyKey::Symbol(sym) => sym
                .minted_atom(&vm.gc_heap)
                .is_some_and(|atom| self.symbols.contains(&atom)),
            _ => self
                .names
                .contains(key.string_name().expect("non-symbol key")),
        }
    }
}
