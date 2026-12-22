//! Prototype resolution and primitive receiver boxing.
//!
//! # Contents
//! `get_prototype_for_op`, non-GC exotic prototype overrides, primitive
//! wrapper prototypes, sloppy-mode `this` boxing, well-known symbols,
//! and `install_global_class`.
//!
//! # Invariants
//! - Moving primitive payloads are re-read from a handle after every wrapper
//!   allocation; raw string, symbol, and bigint handles never cross a GC point.
//! - Sloppy receiver boxing preserves the caller's stack/runtime root domain.
//! - Wrapper prototypes come from traced realm intrinsics; mutable global
//!   constructor bindings do not participate in primitive boxing.
//! - Nullish sloppy receivers use their function's actual linked global; a
//!   disposed source realm fails admission without an ambient substitution.
//!
//! # See also
//! - `crate::allocation_ops` — rooted object allocation helpers.
//! - `crate::object` — primitive wrapper internal-slot installation.
#![allow(unused_imports)]
use crate::*;

impl Interpreter {
    /// Return the realm's shared `%ThrowTypeError%` function.
    ///
    /// Bootstrap installs it as the getter/setter for
    /// `Function.prototype.caller`; unmapped arguments objects reuse
    /// that exact function object for `callee` so Test262's
    /// well-known-intrinsic identity checks observe one realm-local
    /// intrinsic.
    pub(crate) fn restricted_throw_type_error(&self) -> Result<Value, VmError> {
        let prototype = self.function_prototype_object()?;
        match object::get_own_descriptor(prototype, &self.gc_heap, "caller") {
            Some(object::PropertyDescriptor {
                kind:
                    object::DescriptorKind::Accessor {
                        getter: Some(getter),
                        ..
                    },
                ..
            }) => Ok(getter),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Side state for iterator exotics lives in weak tables keyed by the
    /// iterator itself: the entry follows the body across a collection,
    /// and it disappears with it rather than being inherited by whatever
    /// later occupies the address.
    fn iterator_side_key(value: &Value) -> Option<Value> {
        value.as_iterator().map(|_| *value)
    }

    fn iterator_side_lookup(
        &self,
        table: Option<crate::collections::JsWeakMap>,
        key: &Value,
    ) -> Option<Value> {
        crate::collections::weak_map_get_shared(table?, &self.gc_heap, key)
    }

    fn iterator_side_store(
        &mut self,
        table: &mut Option<crate::collections::JsWeakMap>,
        key: Value,
        value: Value,
    ) -> Result<(), VmError> {
        let map = match *table {
            Some(map) => map,
            None => {
                let mut external_visit = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
                    key.trace_value_slots(visitor);
                    value.trace_value_slots(visitor);
                };
                let map = crate::collections::alloc_weak_map_with_roots(
                    &mut self.gc_heap,
                    &mut external_visit,
                )?;
                *table = Some(map);
                map
            }
        };
        let _ = crate::collections::weak_map_set(map, &mut self.gc_heap, key, value);
        Ok(())
    }

    /// Store the allocation-time `[[Prototype]]` selected by
    /// ECMA-262 `GetPrototypeFromConstructor`. GC-backed exotics stamp
    /// their body slot; the address-keyed side table serves only
    /// stable-address (non-GC) payloads.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-getprototypefromconstructor>
    pub(crate) fn set_non_gc_exotic_prototype_override(
        &mut self,
        value: &Value,
        proto: Option<Value>,
    ) {
        if let Some(buffer) = value.as_array_buffer() {
            if let Some(proto) = proto {
                buffer.set_custom_proto(&mut self.gc_heap, proto);
            }
            return;
        }
        if let Some(view) = value.as_data_view() {
            if let Some(proto) = proto {
                view.set_custom_proto(&mut self.gc_heap, proto);
            }
            return;
        }
        if let Some(array) = value.as_typed_array(&self.gc_heap) {
            if let Some(proto) = proto {
                array.set_custom_proto(&mut self.gc_heap, proto);
            }
            return;
        }
        if let Some(key) = Self::iterator_side_key(value) {
            if let Some(proto) = proto {
                let mut table = self.iterator_prototype_overrides.take();
                let stored = self.iterator_side_store(&mut table, key, proto);
                self.iterator_prototype_overrides = table;
                let _ = stored;
            }
            return;
        }
        // Intl bodies carry the override in a traced body slot — their
        // handle is a cage offset that moves under relocation, so an
        // address-keyed side table would go stale.
        if let Some(intl) = value.as_intl(&self.gc_heap)
            && let Some(proto) = proto
        {
            intl.set_prototype_override(&mut self.gc_heap, proto);
        }
    }

    /// The `[[Prototype]]` override stored on an exotic whose prototype
    /// link rides a body slot, if one was installed. Mirrors
    /// [`Self::set_exotic_prototype_override`]'s dispatch.
    pub(crate) fn exotic_prototype_override(&self, value: &Value) -> Option<Value> {
        if value.is_array_buffer()
            || value.is_data_view()
            || value.is_typed_array()
            || value.is_iterator()
            || value.as_intl(&self.gc_heap).is_some()
        {
            return self.non_gc_exotic_prototype_override(value);
        }
        if let Some(map) = value.as_map() {
            return crate::collections::map_prototype_override(map, &self.gc_heap);
        }
        if let Some(set) = value.as_set() {
            return crate::collections::set_prototype_override(set, &self.gc_heap);
        }
        if let Some(map) = value.as_weak_map() {
            return crate::collections::weak_map_prototype_override(map, &self.gc_heap);
        }
        if let Some(set) = value.as_weak_set() {
            return crate::collections::weak_set_prototype_override(set, &self.gc_heap);
        }
        if let Some(generator) = value.as_generator() {
            return generator.prototype_override(&self.gc_heap);
        }
        if let Some(promise) = value.as_promise() {
            return promise.prototype_override(&self.gc_heap);
        }
        if let Some(regexp) = value.as_regexp() {
            return regexp.prototype_override(&self.gc_heap);
        }
        None
    }

    /// Stamp an exotic constructed while an extra realm is active with
    /// THAT realm's intrinsic prototype.
    ///
    /// A body-slot exotic carries no `[[Prototype]]` of its own, so a
    /// prototype walk that finds none falls back to the intrinsic of
    /// whichever realm is active when the walk runs — the wrong realm
    /// once the object crosses back. Constructors skip the override when
    /// `new.target` is their own realm's intrinsic, which is exactly the
    /// case this covers. Same policy as the typed-array, array, and
    /// RegExp realm hooks.
    pub(crate) fn register_exotic_realm_proto(&mut self, value: &Value) {
        if !self.active_realm_is_extra || self.exotic_prototype_override(value).is_some() {
            return;
        }
        let Some(proto) = self.intrinsic_prototype_object_for(value) else {
            return;
        };
        self.set_exotic_prototype_override(value, Value::object(proto));
    }

    /// Install a user-requested `[[Prototype]]` on an exotic whose
    /// prototype link rides a body slot rather than an `ObjectBody`.
    ///
    /// Returns `false` when the value's kind owns no such slot, which
    /// leaves `[[SetPrototypeOf]]` to the caller's other branches.
    pub(crate) fn set_exotic_prototype_override(&mut self, value: &Value, proto: Value) -> bool {
        if value.is_array_buffer()
            || value.is_data_view()
            || value.is_typed_array()
            || value.is_iterator()
            || value.as_intl(&self.gc_heap).is_some()
        {
            self.set_non_gc_exotic_prototype_override(value, Some(proto));
            return true;
        }
        if let Some(map) = value.as_map() {
            crate::collections::set_map_prototype_override(map, &mut self.gc_heap, Some(proto));
            return true;
        }
        if let Some(set) = value.as_set() {
            crate::collections::set_set_prototype_override(set, &mut self.gc_heap, Some(proto));
            return true;
        }
        if let Some(map) = value.as_weak_map() {
            crate::collections::set_weak_map_prototype_override(
                map,
                &mut self.gc_heap,
                Some(proto),
            );
            return true;
        }
        if let Some(set) = value.as_weak_set() {
            crate::collections::set_weak_set_prototype_override(
                set,
                &mut self.gc_heap,
                Some(proto),
            );
            return true;
        }
        if let Some(generator) = value.as_generator() {
            generator.set_prototype_override(&mut self.gc_heap, Some(proto));
            return true;
        }
        if let Some(promise) = value.as_promise() {
            promise.set_prototype_override(&mut self.gc_heap, Some(proto));
            return true;
        }
        if let Some(regexp) = value.as_regexp() {
            regexp.set_prototype_override(&mut self.gc_heap, Some(proto));
            return true;
        }
        if let Some(native) = value.as_native_function() {
            native.set_prototype_override(&mut self.gc_heap, Some(proto));
            return true;
        }
        false
    }

    pub(crate) fn non_gc_exotic_prototype_override(&self, value: &Value) -> Option<Value> {
        if let Some(buffer) = value.as_array_buffer() {
            return buffer.custom_proto(&self.gc_heap);
        }
        if let Some(view) = value.as_data_view() {
            return view.custom_proto(&self.gc_heap);
        }
        if let Some(array) = value.as_typed_array(&self.gc_heap) {
            return array.custom_proto(&self.gc_heap);
        }
        if let Some(key) = Self::iterator_side_key(value) {
            let table = self.iterator_prototype_overrides;
            return self.iterator_side_lookup(table, &key);
        }
        value
            .as_intl(&self.gc_heap)
            .and_then(|intl| intl.prototype_override(&self.gc_heap))
    }

    pub(crate) fn non_gc_exotic_user_props(&self, value: &Value) -> Option<JsObject> {
        if let Some(key) = Self::iterator_side_key(value) {
            let table = self.iterator_user_props;
            return self
                .iterator_side_lookup(table, &key)
                .and_then(|value| value.as_object());
        }
        value
            .as_intl(&self.gc_heap)
            .and_then(|intl| intl.user_props(&self.gc_heap))
    }

    pub(crate) fn ensure_non_gc_exotic_user_props(
        &mut self,
        value: &Value,
    ) -> Result<Option<JsObject>, VmError> {
        if let Some(key) = Self::iterator_side_key(value) {
            if let Some(existing) = self.non_gc_exotic_user_props(value) {
                return Ok(Some(existing));
            }
            let receiver = key;
            let mut external_visit = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
                receiver.trace_value_slots(visitor);
            };
            let bag = crate::object::alloc_dictionary_object_with_roots(
                &mut self.gc_heap,
                &mut external_visit,
            )?;
            let mut table = self.iterator_user_props.take();
            let stored = self.iterator_side_store(&mut table, key, Value::object(bag));
            self.iterator_user_props = table;
            stored?;
            return Ok(Some(bag));
        }
        let Some(intl) = value.as_intl(&self.gc_heap) else {
            return Ok(None);
        };
        if let Some(existing) = intl.user_props(&self.gc_heap) {
            return Ok(Some(existing));
        }
        let receiver = *value;
        let mut external_visit = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
            receiver.trace_value_slots(visitor);
        };
        let bag = crate::object::alloc_dictionary_object_with_roots(
            &mut self.gc_heap,
            &mut external_visit,
        )?;
        // Re-derive the handle after the allocation: the intl body may
        // have moved, but `receiver` was traced across it.
        let intl = receiver
            .as_intl(&self.gc_heap)
            .expect("intl receiver survives the bag allocation");
        intl.set_user_props(&mut self.gc_heap, bag);
        Ok(Some(bag))
    }

    /// `[[GetPrototypeOf]]` for non-Proxy heap values. Centralises
    /// the foundation rule that constructor-shaped Objects whose
    /// stored `[[Prototype]]` is missing — or is the realm's
    /// `%Object.prototype%` (the default link from many bootstrap
    /// installers) — surface as `%Function.prototype%`. Explicit
    /// proto links to anything else (e.g. `Error.[[Prototype]]` =
    /// `%Function.prototype%`, `TypeError.[[Prototype]]` = `Error`)
    /// are honoured verbatim.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-ordinarygetprototypeof>
    pub(crate) fn get_prototype_for_op(&mut self, value: &Value) -> Result<Value, VmError> {
        // §15.7.14 step 6.b — a class constructor's [[Prototype]] is
        // the parent class value (identity preserved in the
        // ctor_proto slot), %Function.prototype% for a base class,
        // or null for `extends null` / a later setPrototypeOf.
        if let Some(c) = value.as_class_constructor() {
            let stored = c.ctor_proto(&self.gc_heap);
            if !stored.is_undefined() {
                return Ok(stored);
            }
            return Ok(Value::object(self.function_prototype_object()?));
        }
        let intrinsic_or_null =
            |this: &mut Self, v: &Value| match this.intrinsic_prototype_object_for(v) {
                Some(o) => Value::object(o),
                None => Value::null(),
            };
        if let Some(obj) = value.as_object() {
            let stored = object::prototype_value(obj, &self.gc_heap);
            let has_construct = object_has_construct_slot(&Value::object(obj), &self.gc_heap);
            if has_construct {
                let function_proto = self.function_prototype_object().ok();
                let object_proto = self.object_prototype_object_opt();
                match &stored {
                    None => {
                        if let Some(fp) = function_proto {
                            return Ok(Value::object(fp));
                        }
                    }
                    Some(p_val) if p_val.as_object().is_some_and(|p| object_proto == Some(p)) => {
                        if let Some(fp) = function_proto {
                            return Ok(Value::object(fp));
                        }
                    }
                    _ => {}
                }
            }
            return Ok(stored.unwrap_or(Value::null()));
        }
        if let Some(t) = value.as_typed_array(&self.gc_heap) {
            if let Some(over) = t.custom_proto(&self.gc_heap) {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(nf) = value.as_native_function() {
            if let Some(over) = nf.prototype_override(&self.gc_heap) {
                return Ok(over);
            }
            return Ok(Value::object(self.function_prototype_object()?));
        }
        if let Some(arr) = value.as_array() {
            if let Some(over) = array::prototype_override(arr, &self.gc_heap) {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(map) = value.as_map() {
            if let Some(over) = crate::collections::map_prototype_override(map, &self.gc_heap) {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(set) = value.as_set() {
            if let Some(over) = crate::collections::set_prototype_override(set, &self.gc_heap) {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(map) = value.as_weak_map() {
            if let Some(over) = crate::collections::weak_map_prototype_override(map, &self.gc_heap)
            {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(set) = value.as_weak_set() {
            if let Some(over) = crate::collections::weak_set_prototype_override(set, &self.gc_heap)
            {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(promise) = value.as_promise() {
            if let Some(over) = promise.prototype_override(&self.gc_heap) {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(regexp) = value.as_regexp() {
            if let Some(over) = regexp.prototype_override(&self.gc_heap) {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(weak_ref) = value.as_weak_ref() {
            if let Some(over) =
                crate::weak_refs::weak_ref_prototype_override(weak_ref, &self.gc_heap)
            {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(registry) = value.as_finalization_registry() {
            if let Some(over) =
                crate::weak_refs::finalization_registry_prototype_override(registry, &self.gc_heap)
            {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if value.as_iterator().is_some() {
            if let Some(over) = self.non_gc_exotic_prototype_override(value) {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(bound) = value.as_bound_function()
            && let Some(over) = bound.prototype_override(&self.gc_heap)
        {
            return Ok(over);
        }
        if value.is_function()
            || value.is_closure()
            || value.is_bound_function()
            || value.is_class_constructor()
        {
            // §10.2 ordinary bytecode functions: the kind prototype
            // (%GeneratorFunction.prototype% et al.) for generator /
            // async flavours — resolved context-free through the
            // shared code space so proto-chain walks (`instanceof`,
            // `Reflect.getPrototypeOf`) see the same graph as
            // property reads — else `%Function.prototype%`.
            let owner = value.as_closure(&self.gc_heap);
            if let Some(function_id) = value
                .as_function()
                .or_else(|| owner.map(|c| c.cached_function_id))
            {
                if let Some(over) = self.ordinary_function_prototype_override(owner, function_id) {
                    return Ok(over);
                }
                // A closure records whether its kind is the ordinary one.
                if owner.is_some_and(|closure| {
                    closure.named_lookup(&self.gc_heap) & crate::closure::CLOSURE_LOOKUP_ORDINARY
                        != 0
                }) {
                    return Ok(Value::object(self.function_prototype_object()?));
                }
                if let crate::code_space::ChunkResolution::Live {
                    function_base,
                    payload,
                } = self.code_space.resolve_chunk(function_id)
                    && let Some(local) = function_id.checked_sub(function_base)
                    && let Some(function) = payload.module.functions.get(local as usize)
                    && let Some(proto) = self.function_kind_prototypes.kind_prototype_for_flags(
                        function.is_generator,
                        function.is_async || function.is_async_generator,
                    )
                {
                    return Ok(Value::object(proto));
                }
            }
            return Ok(Value::object(self.function_prototype_object()?));
        }
        // §10.4 exotic objects (ArrayBuffer / SharedArrayBuffer /
        // DataView / TypedArray) — per-class realm prototype.
        // <https://tc39.es/ecma262/#sec-ordinarygetprototypeof>
        if value.is_array_buffer() || value.is_data_view() || value.is_typed_array() {
            if let Some(over) = self.non_gc_exotic_prototype_override(value) {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if let Some(t) = value.as_temporal(&self.gc_heap) {
            if let Some(over) = t.prototype_override(&self.gc_heap) {
                return Ok(Value::object(over));
            }
            return Ok(self
                .temporal_prototype_object(t.kind())
                .map(Value::object)
                .unwrap_or(Value::null()));
        }
        if let Some(intl) = value.as_intl(&self.gc_heap) {
            if let Some(over) = self.non_gc_exotic_prototype_override(value) {
                return Ok(over);
            }
            return Ok(self.intl_kind_prototype_value(intl.kind().class_name()));
        }
        if let Some(generator) = value.as_generator() {
            if let Some(proto) = generator.prototype_override(&self.gc_heap) {
                return Ok(proto);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        if value.is_iterator() {
            if let Some(over) = self.non_gc_exotic_prototype_override(value) {
                return Ok(over);
            }
            return Ok(intrinsic_or_null(self, value));
        }
        // §20.1.2.10 / §7.1.18 — primitives ToObject then walk
        // wrapper's [[Prototype]].
        if value.is_symbol()
            || value.is_string()
            || value.is_number()
            || value.is_boolean()
            || value.is_big_int()
        {
            return Ok(intrinsic_or_null(self, value));
        }
        Err(self.err_type_mismatch_at("Object.getPrototypeOf", value_kind_name(value)))
    }

    pub(crate) fn object_prototype_object_opt(&self) -> Option<JsObject> {
        // Fast path: typed slot populated by RealmIntrinsics::populate.
        if let Some(proto) = self.realm_intrinsics.object_prototype() {
            return Some(proto);
        }
        // Fallback for embedders that build a non-default global
        // (e.g. feature-gated bootstrap that omits Object).
        let ctor =
            object::get(self.global_this, &self.gc_heap, "Object").and_then(|v| v.as_object())?;
        object::get(ctor, &self.gc_heap, "prototype").and_then(|v| v.as_object())
    }

    pub(crate) fn function_prototype_object(&self) -> Result<JsObject, VmError> {
        // Fast path: typed slot.
        if let Some(proto) = self.realm_intrinsics.function_prototype() {
            return Ok(proto);
        }
        let function_ctor = object::get(self.global_this, &self.gc_heap, "Function")
            .and_then(|v| v.as_object())
            .ok_or(VmError::TypeMismatch)?;
        object::get(function_ctor, &self.gc_heap, "prototype")
            .and_then(|v| v.as_object())
            .ok_or(VmError::TypeMismatch)
    }

    pub(crate) fn is_callable_runtime(&self, value: &Value) -> bool {
        // §10.5.15 — a Proxy is callable only when its target was
        // callable at creation (the heap-blind `is_callable` assumes
        // every proxy is callable). Resolve the real [[Call]] slot here.
        if let Some(proxy) = value.as_proxy() {
            return proxy.is_callable(&self.gc_heap);
        }
        is_callable(value) || object_has_call_slot(value, &self.gc_heap)
    }

    /// Resolve property read on function / closure. Honours user
    /// props via `function_user_props`, lazily allocates
    /// `function_user_props` side table, lazily allocates
    /// `Function.prototype` on first access (§9.2.10
    /// MakeConstructor), and falls back to `name` / `length`
    /// intrinsics. Unknown names return `undefined` per §10.1.8
    /// OrdinaryGet step 4.
    /// Borrow the per-interpreter table of well-known symbol
    /// singletons. The table is constant across the interpreter's
    /// lifetime.
    #[must_use]
    pub fn well_known_symbols(&self) -> &WellKnownSymbols {
        &self.well_known_symbols
    }

    /// Run an intrinsic's well-knowns install hook (the second phase of
    /// the bootstrap registry walk) against this interpreter's heap and
    /// well-known symbol table. Exists because host-side installers
    /// (runtime-builder global classes) hold only `&mut Interpreter`
    /// and the hook needs the heap mutably alongside the symbol table —
    /// a split borrow only this impl can perform.
    pub fn run_install_well_knowns(
        &mut self,
        install: fn(
            &mut otter_gc::GcHeap,
            crate::object::JsObject,
            &WellKnownSymbols,
        ) -> Result<(), crate::js_surface::JsSurfaceError>,
        global: crate::object::JsObject,
    ) -> Result<(), crate::js_surface::JsSurfaceError> {
        install(&mut self.gc_heap, global, &self.well_known_symbols)
    }

    /// Borrow the global symbol registry backing `Symbol.for` /
    /// `Symbol.keyFor`. Returns the same instance across calls.
    #[must_use]
    pub fn symbol_registry(&self) -> &SymbolRegistry {
        &self.symbol_registry
    }

    /// Look up or register a symbol for `key`. Splits borrows over the
    /// registry, the GC heap, and the string heap so callers do not
    /// need to juggle them manually.
    ///
    /// # Errors
    /// Surfaces [`crate::symbol::SymbolRegistryError`] (string or GC
    /// out-of-memory).
    pub fn symbol_for_key(
        &mut self,
        key: &str,
    ) -> Result<JsSymbol, crate::symbol::SymbolRegistryError> {
        self.symbol_registry.for_key(&mut self.gc_heap, key)
    }
}

impl Interpreter {
    pub(crate) fn primitive_wrapper_prototype(
        &self,
        intrinsic: crate::realm_intrinsics::Intrinsic,
    ) -> Result<JsObject, VmError> {
        self.realm_intrinsics
            .get(intrinsic)
            .ok_or(VmError::InvalidOperand)
    }

    pub(crate) fn box_sloppy_this_primitive_runtime_rooted(
        &mut self,
        mut this_value: Value,
        slice_roots: &mut [&mut [Value]],
    ) -> Result<Value, VmError> {
        let object = if let Some(value) = this_value.as_boolean() {
            let proto = self.primitive_wrapper_prototype(
                crate::realm_intrinsics::Intrinsic::BooleanPrototype,
            )?;
            let mut obj = self.alloc_runtime_rooted_object_with_proto(
                proto,
                &mut [&mut this_value],
                slice_roots,
            )?;
            object::set_boolean_data(&mut obj, &mut self.gc_heap, value)?;
            obj
        } else if let Some(value) = this_value.as_number() {
            let proto = self
                .primitive_wrapper_prototype(crate::realm_intrinsics::Intrinsic::NumberPrototype)?;
            let mut obj = self.alloc_runtime_rooted_object_with_proto(
                proto,
                &mut [&mut this_value],
                slice_roots,
            )?;
            object::set_number_data(&mut obj, &mut self.gc_heap, value)?;
            obj
        } else if this_value.as_string(&self.gc_heap).is_some() {
            self.with_handle_scope(|interp, scope| -> Result<JsObject, VmError> {
                let rooted = interp.scoped_value(scope, this_value);
                let proto = interp.primitive_wrapper_prototype(
                    crate::realm_intrinsics::Intrinsic::StringPrototype,
                )?;
                let mut obj =
                    interp.alloc_runtime_rooted_object_with_proto(proto, &mut [], slice_roots)?;
                let value = interp
                    .escape_scoped(rooted)
                    .as_string(&interp.gc_heap)
                    .ok_or(VmError::InvalidOperand)?;
                object::set_string_data(&mut obj, &mut interp.gc_heap, value)?;
                Ok(obj)
            })?
        } else if this_value.as_symbol(&self.gc_heap).is_some() {
            self.with_handle_scope(|interp, scope| -> Result<JsObject, VmError> {
                let rooted = interp.scoped_value(scope, this_value);
                let proto = interp.primitive_wrapper_prototype(
                    crate::realm_intrinsics::Intrinsic::SymbolPrototype,
                )?;
                let mut obj =
                    interp.alloc_runtime_rooted_object_with_proto(proto, &mut [], slice_roots)?;
                let value = interp
                    .escape_scoped(rooted)
                    .as_symbol(&interp.gc_heap)
                    .ok_or(VmError::InvalidOperand)?;
                object::set_symbol_data(&mut obj, &mut interp.gc_heap, value)?;
                Ok(obj)
            })?
        } else if this_value.as_big_int().is_some() {
            self.with_handle_scope(|interp, scope| -> Result<JsObject, VmError> {
                let rooted = interp.scoped_value(scope, this_value);
                let proto = interp.primitive_wrapper_prototype(
                    crate::realm_intrinsics::Intrinsic::BigIntPrototype,
                )?;
                let mut obj =
                    interp.alloc_runtime_rooted_object_with_proto(proto, &mut [], slice_roots)?;
                let value = interp
                    .escape_scoped(rooted)
                    .as_big_int()
                    .ok_or(VmError::InvalidOperand)?;
                object::set_bigint_data(&mut obj, &mut interp.gc_heap, value)?;
                Ok(obj)
            })?
        } else {
            return Ok(this_value);
        };
        Ok(Value::object(object))
    }

    pub(crate) fn box_sloppy_this_primitive_stack_rooted(
        &mut self,
        stack: &ActivationStack,
        mut this_value: Value,
        slice_roots: &mut [&mut [Value]],
    ) -> Result<Value, VmError> {
        let object = if let Some(value) = this_value.as_boolean() {
            let proto = self.primitive_wrapper_prototype(
                crate::realm_intrinsics::Intrinsic::BooleanPrototype,
            )?;
            let mut obj = self.alloc_stack_rooted_object_with_proto(
                stack,
                proto,
                &mut [&mut this_value],
                slice_roots,
            )?;
            object::set_boolean_data(&mut obj, &mut self.gc_heap, value)?;
            obj
        } else if let Some(value) = this_value.as_number() {
            let proto = self
                .primitive_wrapper_prototype(crate::realm_intrinsics::Intrinsic::NumberPrototype)?;
            let mut obj = self.alloc_stack_rooted_object_with_proto(
                stack,
                proto,
                &mut [&mut this_value],
                slice_roots,
            )?;
            object::set_number_data(&mut obj, &mut self.gc_heap, value)?;
            obj
        } else if this_value.as_string(&self.gc_heap).is_some() {
            self.with_handle_scope(|interp, scope| -> Result<JsObject, VmError> {
                let rooted = interp.scoped_value(scope, this_value);
                let proto = interp.primitive_wrapper_prototype(
                    crate::realm_intrinsics::Intrinsic::StringPrototype,
                )?;
                let mut obj = interp.alloc_stack_rooted_object_with_proto(
                    stack,
                    proto,
                    &mut [],
                    slice_roots,
                )?;
                let value = interp
                    .escape_scoped(rooted)
                    .as_string(&interp.gc_heap)
                    .ok_or(VmError::InvalidOperand)?;
                object::set_string_data(&mut obj, &mut interp.gc_heap, value)?;
                Ok(obj)
            })?
        } else if this_value.as_symbol(&self.gc_heap).is_some() {
            self.with_handle_scope(|interp, scope| -> Result<JsObject, VmError> {
                let rooted = interp.scoped_value(scope, this_value);
                let proto = interp.primitive_wrapper_prototype(
                    crate::realm_intrinsics::Intrinsic::SymbolPrototype,
                )?;
                let mut obj = interp.alloc_stack_rooted_object_with_proto(
                    stack,
                    proto,
                    &mut [],
                    slice_roots,
                )?;
                let value = interp
                    .escape_scoped(rooted)
                    .as_symbol(&interp.gc_heap)
                    .ok_or(VmError::InvalidOperand)?;
                object::set_symbol_data(&mut obj, &mut interp.gc_heap, value)?;
                Ok(obj)
            })?
        } else if this_value.as_big_int().is_some() {
            self.with_handle_scope(|interp, scope| -> Result<JsObject, VmError> {
                let rooted = interp.scoped_value(scope, this_value);
                let proto = interp.primitive_wrapper_prototype(
                    crate::realm_intrinsics::Intrinsic::BigIntPrototype,
                )?;
                let mut obj = interp.alloc_stack_rooted_object_with_proto(
                    stack,
                    proto,
                    &mut [],
                    slice_roots,
                )?;
                let value = interp
                    .escape_scoped(rooted)
                    .as_big_int()
                    .ok_or(VmError::InvalidOperand)?;
                object::set_bigint_data(&mut obj, &mut interp.gc_heap, value)?;
                Ok(obj)
            })?
        } else {
            return Ok(this_value);
        };
        Ok(Value::object(object))
    }

    pub(crate) fn object_for_primitive_property_base_stack_rooted(
        &mut self,
        stack: &ActivationStack,
        value: &mut Value,
    ) -> Result<Option<JsObject>, VmError> {
        let object = if let Some(v) = value.as_boolean() {
            let proto = self.primitive_wrapper_prototype(
                crate::realm_intrinsics::Intrinsic::BooleanPrototype,
            )?;
            let mut obj = self.alloc_stack_rooted_object_with_proto(
                stack,
                proto,
                &mut [&mut *value],
                &mut [],
            )?;
            object::set_boolean_data(&mut obj, &mut self.gc_heap, v)?;
            obj
        } else if let Some(v) = value.as_number() {
            let proto = self
                .primitive_wrapper_prototype(crate::realm_intrinsics::Intrinsic::NumberPrototype)?;
            let mut obj = self.alloc_stack_rooted_object_with_proto(
                stack,
                proto,
                &mut [&mut *value],
                &mut [],
            )?;
            object::set_number_data(&mut obj, &mut self.gc_heap, v)?;
            obj
        } else if value.as_string(&self.gc_heap).is_some() {
            let proto = self
                .primitive_wrapper_prototype(crate::realm_intrinsics::Intrinsic::StringPrototype)?;
            let mut obj = self.alloc_stack_rooted_object_with_proto(
                stack,
                proto,
                &mut [&mut *value],
                &mut [],
            )?;
            // `value` rode the allocation as a root; read the moved string
            // from it.
            let v = value
                .as_string(&self.gc_heap)
                .ok_or(VmError::InvalidOperand)?;
            object::set_string_data(&mut obj, &mut self.gc_heap, v)?;
            obj
        } else if value.is_symbol() {
            let proto = self
                .primitive_wrapper_prototype(crate::realm_intrinsics::Intrinsic::SymbolPrototype)?;
            self.alloc_stack_rooted_object_with_proto(stack, proto, &mut [&mut *value], &mut [])?
        } else if value.is_big_int() {
            let proto = self
                .primitive_wrapper_prototype(crate::realm_intrinsics::Intrinsic::BigIntPrototype)?;
            self.alloc_stack_rooted_object_with_proto(stack, proto, &mut [&mut *value], &mut [])?
        } else {
            return Ok(None);
        };
        Ok(Some(object))
    }

    pub(crate) fn this_for_bytecode_call_stack_rooted(
        &mut self,
        function: &CodeBlock,
        stack: &ActivationStack,
        this_value: Value,
        slice_roots: &mut [&mut [Value]],
    ) -> Result<Value, VmError> {
        if function.is_strict || function.is_arrow {
            return Ok(this_value);
        }
        if this_value.as_object().is_some() {
            return Ok(this_value);
        }
        if this_value.is_undefined() || this_value.is_null() {
            Ok(Value::object(self.global_this_for_function(function.id)?))
        } else {
            self.box_sloppy_this_primitive_stack_rooted(stack, this_value, slice_roots)
        }
    }

    /// Install a class-shaped global from a static JS surface spec.
    ///
    /// Product crates use this for centralized bootstrap wiring:
    /// specs stay static, while the actual object allocation and
    /// global mutation happen during one mutator turn.
    pub fn install_global_class(&mut self, spec: &'static ClassSpec) -> Result<(), JsSurfaceError> {
        self.with_runtime_roots(|vm| {
            let global_root = Value::object(vm.global_this);
            let value = ClassBuilder::from_spec_with_raw_and_value_roots(
                &mut vm.gc_heap,
                spec,
                Vec::new(),
                vec![global_root],
            )
            .build()?;
            let descriptor = crate::object::PropertyDescriptor::data(
                value,
                spec.constructor.attrs.writable,
                spec.constructor.attrs.enumerable,
                spec.constructor.attrs.configurable,
            );
            if crate::object::define_own_property(
                vm.global_this,
                &mut vm.gc_heap,
                spec.constructor.name,
                descriptor,
            )? {
                Ok(())
            } else {
                Err(JsSurfaceError::DefinePropertyFailed(spec.constructor.name))
            }
        })
    }
}
