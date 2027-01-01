//! Object internal-method support helpers.
//!
//! These helpers back the VM's spec-shaped object and Proxy internal methods.
//! They are shared by the main `ordinary_*` algorithms, property opcode
//! dispatch, and conversion paths, so they live outside `lib.rs` without being
//! tied to a specific bytecode.
//!
//! # Contents
//! - Proxy trap invocation and validated own-key enumeration.
//! - Object lookup prepares deferred exports before reading storage.
//! - VM property-key conversion, rooting through reentry and own-property lookup.
//! - The value-level `[[Set]]` funnel shared by interpreter and JIT property
//!   stores, including ordinary and exotic receiver phases.
//! - Shared Array length policy for physical arrays and canonical prototypes.
//! - Array indexed semantics and ordinary shaped named/Symbol storage.
//! - String exotic property reads/descriptors.
//! - Proxy invariant validation helpers.
//! - Scoped prototype mutation and one ordinary cycle-check boundary.
//! - Realm constructor prototype lookup.
//! - Protector/shape epoch publication at the existing mutation funnels.
//!
//! # Invariants
//! - Proxy traps are invoked through the normal callable path. Captured targets
//!   stay rooted through reentry and revocation; invariant checks use the
//!   canonical internal method or its already evaluated result.
//! - Get, traps, coercions and their internal-method parents carry the existing
//!   `CommittedValueError` through recursive operations. Completed child calls
//!   retain terminal disposition; fresh local semantic/allocation failures keep
//!   ordinary JavaScript projection. Final dispatch consumes that origin once.
//! - `ordinary_set_data_value` is total for object-like values: specialised
//!   exotics run first and the generic internal-method fallback owns the rest.
//! - String exotic keys only synthesize `length` and index descriptors.
//! - Array expandos own property storage only. The Array owns extensibility,
//!   prototypes and the original receiver at every internal-method boundary.
//! - Constructor prototype lookup preserves existing global-object semantics.
//! - The array-index accessor protector epoch advances only on the existing
//!   latch's `false -> true` transition.
//! - Proxy descriptor trap objects are assembled through canonical scoped
//!   handles; every optional field write re-reads collector-forwarded slots.
//! - The shape epoch covers only actual ordinary-`JsObject` prototype changes
//!   through `set_prototype_value_proxy_aware` (including proxy fallthrough and
//!   class-statics recursion). Array, TypedArray, function-side-table, direct
//!   low-level/bootstrap prototype writes, and property shape transitions do
//!   not advance it.
//!
//! # See also
//! - [`crate::property_dispatch`]
//! - [`crate::object`]

use crate::activation_stack::ActivationStack;
use crate::heap_read::CurrentPayload as _;
use crate::runtime_activation::CommittedValueError;

use smallvec::SmallVec;

use crate::{
    ExecutionContext, Interpreter, JsObject, JsString, Local, Value, VmError, VmPropertyKey,
    abstract_ops, array, descriptor_value, function_metadata, object, string,
};

mod array_define;
mod define;
pub(crate) use define::ScopedDescriptor;
pub(crate) mod descriptor_input;
mod descriptors;
mod for_in;
mod get;
pub(crate) use get::byte_view_expando;
mod keys;
pub(crate) use keys::OwnKeySet;
mod prototype_set;
mod set_delete;

#[derive(Clone, Copy)]
pub(crate) enum ObjectIntegrityLevel {
    Sealed,
    Frozen,
}

/// Stable backing for a borrowed integer or interned computed key.
/// No GC pointer is held in this storage.
#[derive(Default)]
pub(crate) struct KeySpelling {
    digits: itoa::Buffer,
    name: Option<std::sync::Arc<str>>,
}

/// Convert an already-primitive value to a [`VmPropertyKey`] per
/// §7.1.19 step 2-3: Symbol values pass through unchanged; every
/// other primitive coerces to a UTF-16 string spelling.
fn primitive_to_property_key(
    value: Value,
    heap: &otter_gc::GcHeap,
) -> Result<VmPropertyKey<'static>, VmError> {
    if let Some(sym) = value.as_symbol(heap) {
        return Ok(VmPropertyKey::Symbol(sym));
    }
    if let Some(s) = value.as_string(heap) {
        return Ok(VmPropertyKey::OwnedString(s.to_key_spelling(heap)));
    }
    if let Some(n) = value.as_number() {
        return Ok(VmPropertyKey::OwnedString(n.to_display_string()));
    }
    if let Some(b) = value.as_boolean() {
        return Ok(VmPropertyKey::String(if b { "true" } else { "false" }));
    }
    if value.is_null() {
        return Ok(VmPropertyKey::String("null"));
    }
    if value.is_undefined() {
        return Ok(VmPropertyKey::String("undefined"));
    }
    if let Some(b) = value.as_big_int() {
        return Ok(VmPropertyKey::OwnedString(b.to_decimal_string(heap)));
    }
    Err(VmError::TypeMismatch)
}

/// The handler and its callable survive lazy argument construction.
struct ProxyMethod<'s> {
    handler: Local<'s>,
    callable: Local<'s>,
}

impl Interpreter {
    /// Capture the target before GetMethod can revoke the proxy. Forwarding
    /// and invariant checks both use this exact slot. A missing trap needs
    /// neither a materialized JS key nor a descriptor object.
    fn proxy_method<'s>(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        scope: &'s crate::handles::HandleScope,
        proxy: crate::proxy::JsProxy,
        name: &'static str,
    ) -> Result<(Local<'s>, Option<ProxyMethod<'s>>), CommittedValueError> {
        if proxy.is_revoked(&self.gc_heap) {
            return Err(CommittedValueError::JavaScript(self.err_type(
                format!("Cannot perform '{name}' on a proxy that has been revoked").into(),
            )));
        }
        let target = self.scoped_value(scope, proxy.target(&self.gc_heap));
        let handler = self.scoped_value(scope, proxy.handler(&self.gc_heap));
        let method = self.get_scoped(stack, context, handler, &VmPropertyKey::String(name))?;
        if method.is_nullish() {
            return Ok((target, None));
        }
        if !self.is_callable_runtime(&method) {
            return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
        }
        let callable = self.scoped_value(scope, method);
        Ok((target, Some(ProxyMethod { handler, callable })))
    }

    /// A Symbol must stay alive while GetMethod runs. Stable string
    /// spellings need a JS string only when the trap will actually run.
    fn keyed_proxy_method<'s>(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        scope: &'s crate::handles::HandleScope,
        proxy: crate::proxy::JsProxy,
        name: &'static str,
        key: &VmPropertyKey<'_>,
    ) -> Result<(Local<'s>, Option<(ProxyMethod<'s>, Local<'s>)>), CommittedValueError> {
        let symbol = self.scope_key_symbol(scope, key);
        let (target, method) = self.proxy_method(stack, context, scope, proxy, name)?;
        let Some(method) = method else {
            return Ok((target, None));
        };
        let key = match symbol {
            Some(symbol) => symbol,
            None => {
                let value = self
                    .vm_property_key_to_value(key)
                    .map_err(CommittedValueError::JavaScript)?;
                self.scoped_value(scope, value)
            }
        };
        Ok((target, Some((method, key))))
    }

    /// Read the existing argument slots once, immediately before call entry.
    fn call_proxy_method(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        method: ProxyMethod<'_>,
        args: &[Local<'_>],
    ) -> Result<Value, CommittedValueError> {
        let args = args.iter().map(|arg| self.escape_scoped(*arg)).collect();
        self.run_callable_sync_rooted(
            stack,
            context,
            &self.escape_scoped(method.callable),
            self.escape_scoped(method.handler),
            args,
        )
        .map_err(CommittedValueError::completed_call)
    }

    /// Both a successful delete and a negative has trap claim absence.
    fn verify_proxy_absence(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        target: Local<'_>,
        key: &VmPropertyKey<'_>,
        hops: usize,
        trap: &str,
    ) -> Result<(), CommittedValueError> {
        let Some(desc) = self.ordinary_get_own_property_descriptor_value(
            stack,
            context,
            self.escape_scoped(target),
            key,
            hops,
        )?
        else {
            return Ok(());
        };
        if !desc.configurable() {
            return Err(CommittedValueError::JavaScript(self.err_type(
                format!("Proxy {trap} but target has the property as non-configurable").into(),
            )));
        }
        if !self.is_extensible_value(stack, context, &self.escape_scoped(target))? {
            return Err(CommittedValueError::JavaScript(self.err_type(
                format!("Proxy {trap} but target is non-extensible").into(),
            )));
        }
        Ok(())
    }

    pub(crate) fn vm_property_key_to_value(
        &mut self,
        key: &VmPropertyKey,
    ) -> Result<Value, VmError> {
        // An atom already used as a property key owns a canonical string.
        // Exposing the same primitive value to a trap needs no new allocation.
        if let VmPropertyKey::Atom(key) = key
            && key.symbol_handle().is_none()
            && let Some(handle) =
                crate::isolate_names::IsolateNames::of(&self.gc_heap).key_string(key.atom().id())
        {
            return Ok(Value::string(JsString::from_handle(handle, &self.gc_heap)));
        }
        if let Some(key) = key.string_name() {
            Ok(Value::string(JsString::from_key_spelling(
                key,
                &mut self.gc_heap,
            )?))
        } else if let VmPropertyKey::Symbol(sym) = key {
            Ok(Value::symbol(*sym))
        } else {
            unreachable!("every non-string property key is a symbol")
        }
    }

    /// Only string export lookups can evaluate a namespace. Returning a
    /// URL commits the caller to the live binding path, as evaluation can
    /// move the receiver. Falling through to ordinary lookup never collects.
    fn namespace_for_lookup(
        &mut self,
        stack: &mut ActivationStack,
        obj: JsObject,
        name: &str,
    ) -> Result<Option<std::sync::Arc<str>>, CommittedValueError> {
        let Some((url, deferred)) = object::module_namespace(obj, &self.gc_heap) else {
            return Ok(None);
        };
        if deferred {
            if name == "then" {
                return Ok(None);
            }
            self.evaluate_deferred_namespace(stack, &url)?;
        }
        Ok(Some(url))
    }

    /// A converted spelling needs no allocation or root across a call.
    /// Only a Symbol needs a handle when the key is not already a JS value.
    pub(crate) fn scope_key_symbol<'s>(
        &mut self,
        scope: &'s crate::handles::HandleScope,
        key: &VmPropertyKey<'_>,
    ) -> Option<Local<'s>> {
        match key {
            VmPropertyKey::Symbol(symbol) => Some(self.scoped_value(scope, Value::symbol(*symbol))),
            _ => None,
        }
    }

    /// The key after an observable call. String spellings and atom
    /// identities are stable throughout reentry. Re-read a symbol from its
    /// collector-updated handle.
    pub(crate) fn property_key_after_call<'a, 's>(
        &self,
        key: &'a VmPropertyKey<'a>,
        handle: impl Into<Option<Local<'s>>>,
    ) -> Result<VmPropertyKey<'a>, CommittedValueError> {
        Ok(match key {
            VmPropertyKey::Atom(atom) => VmPropertyKey::Atom(*atom),
            VmPropertyKey::String(text) => VmPropertyKey::String(text),
            VmPropertyKey::OwnedString(text) => VmPropertyKey::String(text),
            VmPropertyKey::Symbol(_) => VmPropertyKey::Symbol(
                self.escape_scoped(handle.into().expect("symbol key requires a root"))
                    .as_symbol(&self.gc_heap)
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?,
            ),
        })
    }

    pub(crate) fn lookup_own_vm_property_key(
        &self,
        obj: JsObject,
        key: &VmPropertyKey,
    ) -> object::PropertyLookup {
        let heap = &self.gc_heap;
        let lookup = |key| {
            object::lookup_own_atom_with(obj, heap, key, |shape, atom| {
                self.own_slot_cache
                    .slot(object::shape_body::id_of(shape), atom, || {
                        object::shape_body::shape_slot_of_atom(heap, shape, atom)
                    })
            })
            .lookup
        };
        match key {
            VmPropertyKey::Atom(key) => lookup(*key),
            VmPropertyKey::Symbol(sym) => object::lookup_own_symbol(obj, heap, *sym),
            VmPropertyKey::String(name) => lookup(self.atomized_key(name)),
            VmPropertyKey::OwnedString(name) => lookup(self.atomized_key(name)),
        }
    }

    /// The interned atom of string `key`'s content, recorded on the string
    /// the first time it is found, so later keyed accesses with the same
    /// string decode nothing and skip the interner. A spelling nothing has
    /// interned has no atom and is not recorded: it may be interned later.
    pub(crate) fn string_key_atom(
        &mut self,
        key: crate::string::JsString,
    ) -> Option<crate::property_atom::AtomId> {
        let handle = key.handle();
        if let Some(atom) = self
            .gc_heap
            .read_payload(handle, crate::string::JsStringBody::cached_atom)
        {
            return Some(atom);
        }
        let names = crate::isolate_names::names(&self.gc_heap);
        let atom = match crate::string::gc_body::lookup_atom_in_place(&self.gc_heap, handle, names)
        {
            Some(atom) => atom,
            // A rope's units are materialised into its key spelling.
            None => names.lookup(&key.to_key_spelling(&self.gc_heap)),
        };
        if atom == crate::property_atom::AtomId::NONE {
            return None;
        }
        crate::string::gc_body::cache_atom(&mut self.gc_heap, handle, atom);
        Some(atom)
    }

    /// [`Self::string_key_atom`] with the atom's spelling, which a key built
    /// from it borrows instead of a decoded copy of the string.
    pub(crate) fn interned_string_key(
        &mut self,
        key: crate::string::JsString,
    ) -> Option<(crate::property_atom::AtomId, std::sync::Arc<str>)> {
        let atom = self.string_key_atom(key)?;
        Some((
            atom,
            crate::isolate_names::names(&self.gc_heap)
                .spelling(atom)?
                .clone(),
        ))
    }

    /// A computed access holds the spelling in its caller and roots any
    /// symbol produced by guest conversion. An atom needs no JS string.
    pub(crate) fn scoped_property_key<'a>(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        scope: &'a crate::handles::HandleScope,
        raw: Value,
        storage: &'a mut KeySpelling,
    ) -> Result<VmPropertyKey<'a>, CommittedValueError> {
        use crate::property_atom::{AtomizedPropertyKey, PropertyAtom};
        let primitive = self.evaluate_to_primitive(
            stack,
            context,
            &raw,
            abstract_ops::ToPrimitiveHint::String,
        )?;
        if let Some(index) = primitive.as_i32() {
            return Ok(VmPropertyKey::Atom(
                self.index_atomized_key(index, &mut storage.digits),
            ));
        }
        if let Some(string) = primitive.as_string(&self.gc_heap)
            && let Some((id, name)) = self.interned_string_key(string)
        {
            return Ok(VmPropertyKey::Atom(AtomizedPropertyKey::new(
                PropertyAtom::new(id),
                storage.name.insert(name),
            )));
        }
        let key = primitive_to_property_key(primitive, &self.gc_heap)
            .map_err(CommittedValueError::JavaScript)?;
        self.scope_key_symbol(scope, &key);
        Ok(key)
    }

    /// Keep the spelling in the caller and share the integer atom cache.
    fn index_atomized_key<'a>(
        &mut self,
        index: i32,
        digits: &'a mut itoa::Buffer,
    ) -> crate::property_atom::AtomizedPropertyKey<'a> {
        let name: &'a str = digits.format(index);
        let atom = crate::isolate_names::IsolateNames::of_mut(&mut self.gc_heap)
            .index_atom(index)
            .unwrap_or(crate::property_atom::AtomId::NONE);
        crate::property_atom::AtomizedPropertyKey::new(
            crate::property_atom::PropertyAtom::new(atom),
            name,
        )
    }

    pub(crate) fn atomized_key<'a>(
        &self,
        name: &'a str,
    ) -> crate::property_atom::AtomizedPropertyKey<'a> {
        crate::property_atom::AtomizedPropertyKey::new(
            crate::property_atom::PropertyAtom::new(
                crate::isolate_names::names(&self.gc_heap).lookup(name),
            ),
            name,
        )
    }

    pub(crate) fn string_object_exotic_get(
        &mut self,
        obj: JsObject,
        key: &VmPropertyKey,
    ) -> Result<Option<Value>, VmError> {
        let Some(value) = object::string_data(obj, &self.gc_heap) else {
            return Ok(None);
        };
        let Some(key) = key.string_name() else {
            return Ok(None);
        };
        if key == "length" {
            return Ok(Some(Value::number_u32(value.len())));
        }
        let Ok(index) = key.parse::<u32>() else {
            return Ok(None);
        };
        let Some(unit) = value.char_code_at(index, &self.gc_heap) else {
            return Ok(None);
        };
        Ok(Some(Value::string(JsString::from_utf16_units(
            &[unit],
            &mut self.gc_heap,
        )?)))
    }

    pub(crate) fn string_object_exotic_descriptor(
        &mut self,
        obj: JsObject,
        key: &VmPropertyKey,
    ) -> Result<Option<object::PropertyDescriptor>, VmError> {
        let Some(value) = object::string_data(obj, &self.gc_heap) else {
            return Ok(None);
        };
        string::exotic::descriptor_for_key(value, key, &mut self.gc_heap)
    }

    pub(crate) fn validate_proxy_get_own_property_descriptor(
        &self,
        extensible_target: bool,
        target_desc: Option<&object::PropertyDescriptor>,
        trap_desc: Option<&object::PropertyDescriptor>,
    ) -> Result<(), VmError> {
        match (target_desc, trap_desc) {
            (Some(target_desc), None) => {
                if !target_desc.configurable() || !extensible_target {
                    return Err(self.err_type(
                        ("Proxy getOwnPropertyDescriptor trap cannot hide target property"
                            .to_string())
                        .into(),
                    ));
                }
            }
            (None, Some(trap_desc)) => {
                if !extensible_target || !trap_desc.configurable() {
                    return Err(self.err_type(
                        ("Proxy getOwnPropertyDescriptor trap reported incompatible property"
                            .to_string())
                        .into(),
                    ));
                }
            }
            (Some(target_desc), Some(trap_desc)) => {
                // §10.5.5 steps 15-16 — the completed trap descriptor
                // must be compatible with the target's current one.
                // The per-attribute checks below are step 17's extra
                // non-configurable rules, not a substitute for this.
                if object::validate_descriptor_partial(
                    target_desc,
                    &object::PartialPropertyDescriptor::from_full(trap_desc),
                    &self.gc_heap,
                )
                .is_none()
                {
                    return Err(self.err_type(
                        ("Proxy getOwnPropertyDescriptor trap reported an incompatible \
                          descriptor for a non-configurable target property"
                            .to_string())
                        .into(),
                    ));
                }
                if !trap_desc.configurable() && target_desc.configurable() {
                    return Err(self.err_type(( "Proxy getOwnPropertyDescriptor trap reported non-configurable descriptor for configurable target property".to_string()).into()));
                }
                if !trap_desc.configurable()
                    && matches!(
                        (&target_desc.kind, &trap_desc.kind),
                        (
                            object::DescriptorKind::Data { .. },
                            object::DescriptorKind::Data { .. }
                        )
                    )
                    && target_desc.writable()
                    && !trap_desc.writable()
                {
                    return Err(self.err_type(( "Proxy getOwnPropertyDescriptor trap reported non-writable descriptor for writable target property".to_string()).into()));
                }
            }
            (None, None) => {}
        }
        Ok(())
    }

    pub(crate) fn validate_proxy_get_invariants(
        &self,
        descriptor: Option<&object::PropertyDescriptor>,
        trap_result: &Value,
    ) -> Result<(), VmError> {
        let Some(desc) = descriptor else {
            return Ok(());
        };
        match &desc.kind {
            object::DescriptorKind::Data { value }
                if !desc.configurable()
                    && !desc.writable()
                    && !abstract_ops::same_value(trap_result, value, &self.gc_heap) =>
            {
                return Err(self.err_type(( "Proxy get trap returned incompatible value for non-writable non-configurable property".to_string()).into()));
            }
            object::DescriptorKind::Accessor { getter: None, .. }
                if !desc.configurable() && !trap_result.is_undefined() =>
            {
                return Err(self.err_type(
                    ("Proxy get trap returned value for non-configurable accessor without getter"
                        .to_string())
                    .into(),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// `Temporal.<ClassName>.prototype` lookup. Resolves the named
    /// Temporal class on `globalThis.Temporal` and returns its
    /// `prototype` object, or `None` if either step fails (the
    /// class isn't installed, or its constructor lacks the
    /// data-property prototype slot).
    pub(crate) fn temporal_prototype_object(
        &mut self,
        kind: crate::temporal::TemporalKind,
    ) -> Option<JsObject> {
        let temporal_ns = object::get(self.global_this(), &self.gc_heap, "Temporal")
            .and_then(|v| v.as_object())?;
        let class_value = object::get(temporal_ns, &self.gc_heap, kind.class_name())?;
        if let Some(ctor_obj) = class_value.as_object() {
            return object::get(ctor_obj, &self.gc_heap, "prototype").and_then(|v| v.as_object());
        }
        if let Some(ctor) = class_value.as_native_function() {
            let descriptor = ctor.own_property_descriptor(&self.gc_heap, "prototype")?;
            return descriptor_value(&descriptor).as_object();
        }
        None
    }

    pub(crate) fn constructor_prototype_value(
        &mut self,
        constructor_name: &str,
    ) -> Result<Value, VmError> {
        // The realm's own intrinsic, not `globalThis[name].prototype`:
        // replacing a global constructor must not change the prototype
        // an internal allocation stamps on a new object. The lookup also
        // avoids the global → ctor → prototype double-walk that fires on
        // every `OrdinaryCreateFromConstructor` style allocation.
        let cached = crate::realm_intrinsics::Intrinsic::from_constructor_name(constructor_name)
            .and_then(|slot| self.realm_intrinsics().get(slot));
        if let Some(proto) = cached {
            return Ok(Value::object(proto));
        }
        let Some(v) = object::get(self.global_this(), &self.gc_heap, constructor_name) else {
            return Err(VmError::InvalidOperand);
        };
        if let Some(constructor) = v.as_object() {
            return Ok(
                object::get(constructor, &self.gc_heap, "prototype").unwrap_or(Value::null())
            );
        }
        if let Some(ctor) = v.as_native_function() {
            return match ctor.own_property_descriptor(&self.gc_heap, "prototype") {
                Some(descriptor) => Ok(descriptor_value(&descriptor)),
                _ => Ok(Value::null()),
            };
        }
        if let Some(class) = v.as_class_constructor() {
            return Ok(Value::object(class.prototype(&self.gc_heap)));
        }
        Err(VmError::InvalidOperand)
    }

    /// §10.5.4 / §10.1.4 — value-level `[[PreventExtensions]]`.
    pub(crate) fn prevent_extensions_value(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        value: &Value,
    ) -> Result<bool, CommittedValueError> {
        if let Some(proxy) = value.as_proxy() {
            return self.with_handle_scope(|interp, scope| {
                let (target_handle, method) =
                    interp.proxy_method(stack, context, scope, proxy, "preventExtensions")?;
                let Some(method) = method else {
                    return interp.prevent_extensions_value(
                        stack,
                        context,
                        &interp.escape_scoped(target_handle),
                    );
                };
                let result = interp.call_proxy_method(stack, context, method, &[target_handle])?;
                let ok = result.to_boolean(&interp.gc_heap);
                if ok
                    && interp.is_extensible_value(
                        stack,
                        context,
                        &interp.escape_scoped(target_handle),
                    )?
                {
                    return Err(CommittedValueError::JavaScript(
                        interp.err_type(
                            "Proxy preventExtensions trap succeeded but target is still extensible"
                                .into(),
                        ),
                    ));
                }
                Ok(ok)
            });
        }
        self.prevent_extensions_non_proxy(value)
            .map_err(CommittedValueError::JavaScript)
    }

    /// Only the proxy branch of [[PreventExtensions]] can reenter guest code.
    fn prevent_extensions_non_proxy(&mut self, value: &Value) -> Result<bool, VmError> {
        if let Some(mut obj) = value.as_object() {
            object::prevent_extensions(&mut obj, &mut self.gc_heap)?;
            return Ok(true);
        }
        // §10.4.5.4 TypedArray [[PreventExtensions]] returns `false` when
        // `IsTypedArrayFixedLength(O)` is false, so the internal method —
        // and therefore `Object.preventExtensions`/`freeze`/`seal` —
        // throws. A view is *not* fixed-length when it length-tracks its
        // buffer, or when it has an explicit length over a non-shared
        // resizable buffer (which can shrink the view out of bounds). A
        // view over a fixed-length buffer, or a fixed-length view over a
        // growable SharedArrayBuffer (which only grows, never shrinks),
        // is fixed-length and succeeds; its extensibility lives on the
        // lazy expando bag (elements are exempt from [[Extensible]]).
        if let Some(t) = value.as_typed_array(&self.gc_heap) {
            let buffer = t.buffer(&self.gc_heap);
            let fixed_length = !t.is_length_tracking(&self.gc_heap)
                && (!buffer.is_resizable(&self.gc_heap) || buffer.is_shared());
            if !fixed_length {
                return Ok(false);
            }
            let bag =
                crate::property_dispatch::typed_array_ensure_expando_pub(&mut self.gc_heap, &t)?;
            object::prevent_extensions(&mut { bag }, &mut self.gc_heap)?;
            return Ok(true);
        }
        if let Some(arr) = value.as_array() {
            array::prevent_extensions(arr, &mut self.gc_heap)?;
            return Ok(true);
        }
        if let Some(native) = value.as_native_function() {
            native.prevent_extensions(&mut self.gc_heap)?;
            return Ok(true);
        }
        if let Some(bound) = value.as_bound_function() {
            let bag = crate::function_metadata::bound_own_properties(&bound, &self.gc_heap);
            object::prevent_extensions(&mut { bag }, &mut self.gc_heap)?;
            return Ok(true);
        }
        // A class constructor's own (static) properties live on its statics
        // object, so that is where [[Extensible]] has to live too — otherwise
        // `preventExtensions` on a class is silently a no-op and static fields
        // keep being installed.
        if let Some(class) = value.as_class_constructor() {
            let statics = class.statics(&self.gc_heap);
            object::prevent_extensions(&mut { statics }, &mut self.gc_heap)?;
            return Ok(true);
        }
        let owner = value.as_closure(&self.gc_heap);
        let fid = value
            .as_function()
            .or_else(|| owner.map(|c| c.cached_function_id));
        if let Some(function_id) = fid {
            self.ordinary_function_prevent_extensions(owner, function_id);
            return Ok(true);
        }
        if let Some(regexp) = value.as_regexp() {
            regexp.prevent_extensions(&mut self.gc_heap)?;
            return Ok(true);
        }
        if value.is_map()
            || value.is_set()
            || value.is_weak_map()
            || value.is_weak_set()
            || value.is_generator()
        {
            // Materialise the expando and mark it non-extensible so the
            // collection reports [[IsExtensible]] = false and rejects
            // further own-property additions.
            let bag = self.collection_ensure_expando(value)?;
            object::prevent_extensions(&mut { bag }, &mut self.gc_heap)?;
            return Ok(true);
        }
        if let Some(promise) = value.as_promise() {
            // Same shape as the collections above: a promise's own properties
            // live on a lazy bag, and [[IsExtensible]] reads that bag, so the
            // flag has nowhere to live until the bag exists.
            let bag =
                crate::property_dispatch::promise_ensure_expando_pub(&mut self.gc_heap, &promise)?;
            object::prevent_extensions(&mut { bag }, &mut self.gc_heap)?;
            return Ok(true);
        }
        Ok(true)
    }

    pub(crate) fn value_has_proxy_aware_prototype(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        current_handle: Local<'_>,
        target_handle: Local<'_>,
    ) -> Result<bool, CommittedValueError> {
        for hops in 0..object::PROTO_CHAIN_HARD_CAP {
            let current = self.escape_scoped(current_handle);
            let next = self.ordinary_get_prototype_value(stack, context, current, hops)?;
            self.set_scoped(current_handle, next);
            let current = self.escape_scoped(current_handle);
            if current.is_null() {
                return Ok(false);
            }
            let target_proto = self.escape_scoped(target_handle);
            if abstract_ops::same_value(&current, &target_proto, &self.gc_heap) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Object and Reflect expose the same descriptor after target validation.
    pub(crate) fn own_property_descriptor_object(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        target: Value,
        key: Value,
    ) -> Result<Value, CommittedValueError> {
        let Some(descriptor) =
            self.get_own_property_descriptor_for_value(stack, context, target, key)?
        else {
            return Ok(Value::undefined());
        };
        self.with_handle_scope(|vm, scope| {
            let value = vm
                .scoped_descriptor_object(scope, &descriptor)
                .map_err(CommittedValueError::JavaScript)?;
            Ok(vm.escape_scoped(value))
        })
    }

    /// Key coercion can move the target. Only a primitive key is available
    /// to a context-free native call.
    pub(crate) fn get_own_property_descriptor_for_value(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        target: Value,
        key: Value,
    ) -> Result<Option<object::PropertyDescriptor>, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let target = vm.scoped_value(scope, target);
            let mut spelling = Default::default();
            let key = match context {
                Some(context) => {
                    vm.scoped_property_key(stack, context, scope, key, &mut spelling)?
                }
                None => primitive_to_property_key(key, &vm.gc_heap)
                    .map_err(CommittedValueError::JavaScript)?,
            };
            // Prototype methods coerce the key before rejecting a nullish
            // receiver. Static methods have checked the target on entry.
            if vm.escape_scoped(target).is_nullish() {
                return Err(CommittedValueError::JavaScript(
                    vm.err_type("cannot convert null or undefined to object".into()),
                ));
            }
            vm.ordinary_get_own_property_descriptor_value(
                stack,
                context,
                vm.escape_scoped(target),
                &key,
                0,
            )
        })
    }

    /// §7.1.19 `ToPropertyKey(value)` — synchronous variant for native
    /// dispatch paths (`hasOwnProperty`, `propertyIsEnumerable`,
    /// `getOwnPropertyDescriptor`, …) that need to coerce a non-
    /// primitive `V` to a property key without the call-frame ladder.
    ///
    /// 1. `key = ? ToPrimitive(V, hint = string)`.
    /// 2. If `key` is a Symbol, return `key`.
    /// 3. Else return `ToString(key)`.
    ///
    /// For objects without `[Symbol.toPrimitive]`, falls back to the
    /// §7.1.1.1 `OrdinaryToPrimitive` `toString`/`valueOf` ladder. The
    /// `@@toPrimitive` trap is invoked synchronously via
    /// [`Self::run_callable_sync`] when present.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-topropertykey>
    /// - <https://tc39.es/ecma262/#sec-toprimitive>
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_property_key_sync(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        value: Value,
    ) -> Result<VmPropertyKey<'static>, CommittedValueError> {
        let primitive = self.evaluate_to_primitive(
            stack,
            context,
            &value,
            abstract_ops::ToPrimitiveHint::String,
        )?;
        primitive_to_property_key(primitive, &self.gc_heap).map_err(CommittedValueError::JavaScript)
    }
}

/// Convert a PropertyKey-typed [`Value`] (String or Symbol) into a
/// [`VmPropertyKey`]. Caller is responsible for ensuring the value
/// actually holds a PropertyKey-typed entry; anything else is a
/// `TypeMismatch`.
pub(crate) fn property_key_from_value(
    value: &Value,
    heap: &otter_gc::GcHeap,
) -> Result<VmPropertyKey<'static>, VmError> {
    if let Some(s) = value.as_string(heap) {
        return Ok(VmPropertyKey::OwnedString(s.to_key_spelling(heap)));
    }
    if let Some(sym) = value.as_symbol(heap) {
        return Ok(VmPropertyKey::Symbol(sym));
    }
    Err(VmError::TypeMismatch)
}
