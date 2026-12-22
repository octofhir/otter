//! Object internal-method support helpers.
//!
//! These helpers back the VM's spec-shaped object and Proxy internal methods.
//! They are shared by the main `ordinary_*` algorithms, property opcode
//! dispatch, and conversion paths, so they live outside `lib.rs` without being
//! tied to a specific bytecode.
//!
//! # Contents
//! - Proxy trap invocation.
//! - VM property-key conversion and own-property lookup helpers.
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
use crate::runtime_activation::CommittedValueError;
use std::collections::BTreeSet;

use smallvec::SmallVec;

use crate::{
    ExecutionContext, Interpreter, JsObject, JsString, Local, Value, VmError, VmGetOutcome,
    VmPropertyKey, abstract_ops, array, descriptor_value, function_metadata, object, string,
};

mod array_define;
mod define;
pub(crate) mod descriptor_input;
mod descriptors;
mod for_in;
mod get;
pub(crate) use get::byte_view_expando;
mod keys;
mod prototype_set;
mod set_delete;

#[derive(Clone, Copy)]
pub(crate) enum ObjectIntegrityLevel {
    Sealed,
    Frozen,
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

fn property_key_value_to_vm_key(
    interp: &Interpreter,
    value: &Value,
    heap: &otter_gc::GcHeap,
) -> Result<VmPropertyKey<'static>, VmError> {
    if let Some(s) = value.as_string(heap) {
        return Ok(VmPropertyKey::OwnedString(s.to_key_spelling(heap)));
    }
    if let Some(sym) = value.as_symbol(heap) {
        return Ok(VmPropertyKey::Symbol(sym));
    }
    Err(interp.err_type(("property key must be a string or symbol".to_string()).into()))
}

fn descriptor_to_lookup(desc: object::PropertyDescriptor) -> object::PropertyLookup {
    match desc.kind {
        object::DescriptorKind::Data { value } => object::PropertyLookup::Data {
            value,
            flags: desc.flags,
        },
        object::DescriptorKind::Accessor { getter, setter } => object::PropertyLookup::Accessor {
            getter,
            setter,
            flags: desc.flags,
        },
    }
}

/// Result of a Proxy trap dispatch: either the trap's return value, or
/// the [[ProxyTarget]] snapshot taken BEFORE the observable trap lookup
/// (§10.5.* step "Let target be O.[[ProxyTarget]]") — the handler get
/// can revoke the proxy as a side effect, and the fallthrough must keep
/// operating on the pre-revocation target.
pub(crate) enum ProxyTrap {
    /// The trap ran; its result.
    Trapped(Value),
    /// No trap installed — fall through to `target`'s internal method.
    NoTrap {
        /// The pre-lookup [[ProxyTarget]] snapshot.
        target: Value,
    },
}

impl Interpreter {
    /// §28.2 — call a Proxy handler trap. When the trap is missing,
    /// returns [`ProxyTrap::NoTrap`] with the pre-lookup target so the
    /// caller can fall through to the target's behaviour. When the trap
    /// exists, invokes it with `(target, ...trap_args)` (per spec each
    /// trap takes the target as its first explicit argument; subsequent
    /// ones come from `args`) and returns the result.
    pub(crate) fn invoke_proxy_trap(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        proxy: &crate::proxy::JsProxy,
        trap: &str,
        args: SmallVec<[Value; 8]>,
    ) -> Result<ProxyTrap, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let proxy_handle = interp.scoped_value(scope, Value::proxy(*proxy));
            let arg_handles: SmallVec<[Local<'_>; 8]> = args
                .into_iter()
                .map(|value| interp.scoped_value(scope, value))
                .collect();

            let proxy = interp
                .escape_scoped(proxy_handle)
                .as_proxy()
                .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
            if proxy.is_revoked(&interp.gc_heap) {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            }
            let target_handle = interp.scoped_value(scope, proxy.target(&interp.gc_heap));
            let handler_handle = interp.scoped_value(scope, proxy.handler(&interp.gc_heap));
            let trap_key = VmPropertyKey::String(trap);
            let base_handle = interp.scoped_value(scope, interp.escape_scoped(handler_handle));
            let trap_value = match interp.ordinary_get_value_scoped(
                stack,
                context,
                scope,
                base_handle,
                handler_handle,
                &trap_key,
                0,
            )? {
                VmGetOutcome::Value(value) => value,
                VmGetOutcome::InvokeGetter { getter } => interp
                    .run_callable_sync_rooted(
                        stack,
                        context,
                        &getter,
                        interp.escape_scoped(handler_handle),
                        SmallVec::new(),
                    )
                    .map_err(CommittedValueError::completed_call)?,
            };
            let trap_handle = interp.scoped_value(scope, trap_value);
            let trap_value = interp.escape_scoped(trap_handle);
            if trap_value.is_nullish() {
                return Ok(ProxyTrap::NoTrap {
                    target: interp.escape_scoped(target_handle),
                });
            }
            if !interp.is_callable_runtime(&trap_value) {
                return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
            }
            let current_args = arg_handles
                .into_iter()
                .map(|handle| interp.escape_scoped(handle))
                .collect();
            let result = interp
                .run_callable_sync_rooted(
                    stack,
                    context,
                    &interp.escape_scoped(trap_handle),
                    interp.escape_scoped(handler_handle),
                    current_args,
                )
                .map_err(CommittedValueError::completed_call)?;
            Ok(ProxyTrap::Trapped(result))
        })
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

    /// The key after an observable trap call. String spellings and atom
    /// identities are stable throughout reentry. Re-read a symbol from its
    /// collector-updated handle.
    fn proxy_key_after_call<'a>(
        &self,
        key: &'a VmPropertyKey<'a>,
        handle: Local<'_>,
    ) -> Result<VmPropertyKey<'a>, CommittedValueError> {
        Ok(match key {
            VmPropertyKey::Atom(atom) => VmPropertyKey::Atom(*atom),
            VmPropertyKey::String(text) => VmPropertyKey::String(text),
            VmPropertyKey::OwnedString(text) => VmPropertyKey::String(text),
            VmPropertyKey::Symbol(_) => VmPropertyKey::Symbol(
                self.escape_scoped(handle)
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
        self.gc_heap
            .with_payload(handle, |body| body.set_cached_atom(atom));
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

    /// The atom a keyed access's property key names hidden-class slots by:
    /// an interned string's or a canonical integer's, with its spelling, or
    /// a symbol's, minted on first use, with the symbol. `None` for any
    /// other key, and for a string or integer no name spells.
    pub(crate) fn keyed_property_atom(
        &mut self,
        key: Value,
    ) -> Option<(
        crate::property_atom::AtomId,
        Option<std::sync::Arc<str>>,
        Option<crate::symbol::SymbolHandle>,
    )> {
        if let Some(string) = key.as_string(&self.gc_heap) {
            let (atom, name) = self.interned_string_key(string)?;
            return Some((atom, Some(name), None));
        }
        // A canonical integer key's name is its decimal spelling: the
        // isolate's integer-key cache answers its atom without formatting.
        if let Some(index) = key.as_i32() {
            let atom =
                crate::isolate_names::IsolateNames::of_mut(&mut self.gc_heap).index_atom(index)?;
            let name = crate::isolate_names::names(&self.gc_heap)
                .spelling(atom)?
                .clone();
            return Some((atom, Some(name), None));
        }
        let symbol = key.as_symbol(&self.gc_heap)?;
        let atom = symbol.property_atom(&mut self.gc_heap);
        Some((atom, None, Some(symbol.handle())))
    }

    /// The named bag an Array keeps its own properties in, with the atom of
    /// a keyed access's name key, when the key is one the bag can own: a
    /// symbol, a negative Int32, or an interned non-index name other than `length`.
    pub(crate) fn array_bag_name_key(
        &mut self,
        receiver: Value,
        key: Value,
    ) -> Option<(
        object::JsObject,
        crate::property_atom::AtomId,
        Option<std::sync::Arc<str>>,
        Option<crate::symbol::SymbolHandle>,
    )> {
        let bag = crate::array::expando_object(receiver.as_array()?, &self.gc_heap)?;
        // A dense index can never be an expando. Avoid looking up its name
        // even on an array that also has named properties.
        if key.as_i32().is_some_and(|index| index >= 0) {
            return None;
        }
        let (atom, name, symbol) = self.keyed_property_atom(key)?;
        if let Some(name) = name.as_deref()
            && (name == "length" || object::array_index_property_name(name).is_some())
        {
            return None;
        }
        Some((bag, atom, name, symbol))
    }

    /// The atomized key of the Int32 property key `index`, spelled in
    /// `digits`. Both signs find their atom through the isolate's
    /// integer-key cache and leaves it there for generated keyed accesses.
    pub(crate) fn index_atomized_key<'a>(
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
                if !is_compatible_partial_descriptor(
                    target_desc,
                    &complete_descriptor_as_partial(trap_desc),
                    &self.gc_heap,
                ) {
                    return Err(self.err_type(
                        ("Proxy getOwnPropertyDescriptor trap reported an incompatible \
                          descriptor for a non-configurable target property"
                            .to_string())
                        .into(),
                    ));
                }
                if !target_desc.configurable() && trap_desc.configurable() {
                    return Err(self.err_type(( "Proxy getOwnPropertyDescriptor trap reported configurable descriptor for non-configurable target property".to_string()).into()));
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
        let temporal_ns =
            object::get(self.global_this, &self.gc_heap, "Temporal").and_then(|v| v.as_object())?;
        let class_value = object::get(temporal_ns, &self.gc_heap, kind.class_name())?;
        if let Some(ctor_obj) = class_value.as_object() {
            return object::get(ctor_obj, &self.gc_heap, "prototype").and_then(|v| v.as_object());
        }
        if let Some(ctor) = class_value.as_native_function() {
            let descriptor = ctor
                .own_property_descriptor(&mut self.gc_heap, "prototype")
                .ok()
                .flatten()?;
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
            .and_then(|slot| self.realm_intrinsics.get(slot));
        if let Some(proto) = cached {
            return Ok(Value::object(proto));
        }
        let Some(v) = object::get(self.global_this, &self.gc_heap, constructor_name) else {
            return Err(VmError::InvalidOperand);
        };
        if let Some(constructor) = v.as_object() {
            return Ok(
                object::get(constructor, &self.gc_heap, "prototype").unwrap_or(Value::null())
            );
        }
        if let Some(ctor) = v.as_native_function() {
            return match ctor.own_property_descriptor(&mut self.gc_heap, "prototype") {
                Ok(Some(descriptor)) => Ok(descriptor_value(&descriptor)),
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
        context: &ExecutionContext,
        value: &Value,
    ) -> Result<bool, CommittedValueError> {
        // A deferred namespace already reports non-extensible; succeed
        // without freezing the backing object so pending export
        // properties can still be installed on first access.
        if let Some(obj) = value.as_object()
            && object::deferred_namespace_target(obj, &self.gc_heap).is_some()
            && !object::deferred_namespace_is_populated(obj, &self.gc_heap)
        {
            return Ok(true);
        }
        if let Some(proxy) = value.as_proxy() {
            if proxy.is_revoked(&self.gc_heap) {
                return Err(CommittedValueError::JavaScript(
                    self.err_type(
                        ("Cannot perform 'preventExtensions' on a proxy that has been revoked"
                            .to_string())
                        .into(),
                    ),
                ));
            }
            return self.with_handle_scope(|interp, scope| {
                let proxy_handle = interp.scoped_value(scope, Value::proxy(proxy));
                let target_handle = interp.scoped_value(scope, proxy.target(&interp.gc_heap));
                let proxy = interp
                    .escape_scoped(proxy_handle)
                    .as_proxy()
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                let trap_args: SmallVec<[Value; 8]> =
                    smallvec::smallvec![interp.escape_scoped(target_handle)];
                match interp.invoke_proxy_trap(
                    stack,
                    Some(context),
                    &proxy,
                    "preventExtensions",
                    trap_args,
                )? {
                    crate::object_internal_ops::ProxyTrap::Trapped(result) => {
                        let ok = result.to_boolean(&interp.gc_heap);
                        if ok
                            && interp.is_extensible_value(
                                stack,
                                Some(context),
                                &interp.escape_scoped(target_handle),
                            )?
                        {
                            return Err(CommittedValueError::JavaScript(interp.err_type(
                                "Proxy preventExtensions trap succeeded but target is still extensible"
                                    .into(),
                            )));
                        }
                        Ok(ok)
                    }
                    crate::object_internal_ops::ProxyTrap::NoTrap {
                        target: fallthrough_target,
                    } => interp.prevent_extensions_value(stack, context, &fallthrough_target),
                }
            });
        }
        self.prevent_extensions_non_proxy(value)
            .map_err(CommittedValueError::JavaScript)
    }

    /// The `[[PreventExtensions]]` family dispatch for every receiver kind
    /// except Proxy, whose trap needs a reentrant call.
    ///
    /// Shared with `Object.preventExtensions`, which has no reentry state and
    /// would otherwise carry a second, silently diverging list of families.
    pub(crate) fn prevent_extensions_non_proxy(&mut self, value: &Value) -> Result<bool, VmError> {
        self.with_runtime_roots(|vm| {
            if let Some(mut obj) = value.as_object() {
                object::prevent_extensions(&mut obj, &mut vm.gc_heap)?;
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
            if let Some(t) = value.as_typed_array(&vm.gc_heap) {
                let buffer = t.buffer(&vm.gc_heap);
                let fixed_length = !t.is_length_tracking(&vm.gc_heap)
                    && (!buffer.is_resizable(&vm.gc_heap) || buffer.is_shared());
                if !fixed_length {
                    return Ok(false);
                }
                let bag =
                    crate::property_dispatch::typed_array_ensure_expando_pub(&mut vm.gc_heap, &t)?;
                object::prevent_extensions(&mut { bag }, &mut vm.gc_heap)?;
                return Ok(true);
            }
            if let Some(arr) = value.as_array() {
                array::prevent_extensions(arr, &mut vm.gc_heap)?;
                return Ok(true);
            }
            if let Some(native) = value.as_native_function() {
                native.prevent_extensions(&mut vm.gc_heap)?;
                return Ok(true);
            }
            if let Some(bound) = value.as_bound_function() {
                let bag = crate::function_metadata::bound_own_properties(&bound, &vm.gc_heap);
                object::prevent_extensions(&mut { bag }, &mut vm.gc_heap)?;
                return Ok(true);
            }
            // A class constructor's own (static) properties live on its statics
            // object, so that is where [[Extensible]] has to live too — otherwise
            // `preventExtensions` on a class is silently a no-op and static fields
            // keep being installed.
            if let Some(class) = value.as_class_constructor() {
                let statics = class.statics(&vm.gc_heap);
                object::prevent_extensions(&mut { statics }, &mut vm.gc_heap)?;
                return Ok(true);
            }
            let owner = value.as_closure(&vm.gc_heap);
            let fid = value
                .as_function()
                .or_else(|| owner.map(|c| c.cached_function_id));
            if let Some(function_id) = fid {
                vm.ordinary_function_prevent_extensions(owner, function_id);
                return Ok(true);
            }
            if let Some(regexp) = value.as_regexp() {
                regexp.prevent_extensions(&mut vm.gc_heap)?;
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
                let bag = vm.collection_ensure_expando(value)?;
                object::prevent_extensions(&mut { bag }, &mut vm.gc_heap)?;
                return Ok(true);
            }
            if let Some(promise) = value.as_promise() {
                // Same shape as the collections above: a promise's own properties
                // live on a lazy bag, and [[IsExtensible]] reads that bag, so the
                // flag has nowhere to live until the bag exists.
                let bag = crate::property_dispatch::promise_ensure_expando_pub(
                    &mut vm.gc_heap,
                    &promise,
                )?;
                object::prevent_extensions(&mut { bag }, &mut vm.gc_heap)?;
                return Ok(true);
            }
            Ok(true)
        })
    }

    pub(crate) fn instanceof_target_prototype(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        rhs: &Value,
    ) -> Result<Option<Value>, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let rhs_handle = interp.scoped_value(scope, *rhs);
            interp.instanceof_target_prototype_scoped(stack, context, rhs_handle)
        })
    }

    fn instanceof_target_prototype_scoped(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        rhs_handle: Local<'_>,
    ) -> Result<Option<Value>, CommittedValueError> {
        let rhs = self.escape_scoped(rhs_handle);
        // A closure whose `prototype` slot holds an object answers from it:
        // the slot exists only for a function with that non-configurable
        // data property, so nothing observable runs, and no code chunk needs
        // resolving.
        if let Some(closure) = rhs.as_closure(&self.gc_heap)
            && let Some((value, _)) = closure.prototype_slot(&self.gc_heap)
            && value.as_object().is_some()
        {
            return Ok(Some(value));
        }
        if rhs.is_object() || rhs.is_proxy() {
            let key = VmPropertyKey::String("prototype");
            return match self.ordinary_get_value(stack, Some(context), rhs, rhs, &key, 0)? {
                VmGetOutcome::Value(v) if v.is_undefined() => {
                    Ok(Some(self.escape_scoped(rhs_handle)))
                }
                VmGetOutcome::Value(value) if value.is_object_type() || value.is_proxy() => {
                    Ok(Some(value))
                }
                VmGetOutcome::Value(_) => Err(CommittedValueError::JavaScript(
                    self.err_type(("instanceof prototype is not an object".to_string()).into()),
                )),
                VmGetOutcome::InvokeGetter { getter } => {
                    let args: SmallVec<[Value; 8]> = SmallVec::new();
                    let receiver = self.escape_scoped(rhs_handle);
                    let value = self
                        .run_callable_sync_rooted(stack, Some(context), &getter, receiver, args)
                        .map_err(CommittedValueError::completed_call)?;
                    if value.is_object_type() || value.is_proxy() {
                        Ok(Some(value))
                    } else {
                        Err(CommittedValueError::JavaScript(self.err_type(
                            ("instanceof prototype is not an object".to_string()).into(),
                        )))
                    }
                }
            };
        }
        let rhs = self.escape_scoped(rhs_handle);
        let fid = rhs
            .as_function()
            .or_else(|| rhs.as_closure(&self.gc_heap).map(|c| c.cached_function_id));
        if let Some(function_id) = fid {
            let owner = rhs.as_closure(&self.gc_heap);
            let value = self.function_property_get_with_receiver(
                stack,
                context,
                owner,
                function_id,
                Some(rhs),
                "prototype",
            )?;
            return if value.is_object_type() || value.is_proxy() {
                Ok(Some(value))
            } else {
                Err(CommittedValueError::JavaScript(self.err_type(
                    ("instanceof prototype is not an object".to_string()).into(),
                )))
            };
        }
        if let Some(class) = rhs.as_class_constructor() {
            return Ok(Some(Value::object(class.prototype(&self.gc_heap))));
        }
        if let Some(native) = rhs.as_native_function() {
            let desc = native
                .own_property_descriptor(&mut self.gc_heap, "prototype")
                .map_err(VmError::from)
                .map_err(CommittedValueError::JavaScript)?;
            let value = match desc {
                Some(object::PropertyDescriptor {
                    kind: object::DescriptorKind::Data { value },
                    ..
                }) => value,
                Some(object::PropertyDescriptor {
                    kind: object::DescriptorKind::Accessor { getter, .. },
                    ..
                }) => match getter {
                    Some(getter) if abstract_ops::is_callable(&getter) => {
                        let args: SmallVec<[Value; 8]> = SmallVec::new();
                        let receiver = self.escape_scoped(rhs_handle);
                        self.run_callable_sync_rooted(stack, Some(context), &getter, receiver, args)
                            .map_err(CommittedValueError::completed_call)?
                    }
                    _ => Value::undefined(),
                },
                None => Value::undefined(),
            };
            return if value.is_object_type() || value.is_proxy() {
                Ok(Some(value))
            } else {
                Err(CommittedValueError::JavaScript(self.err_type(
                    ("instanceof prototype is not an object".to_string()).into(),
                )))
            };
        }
        Ok(None)
    }

    pub(crate) fn value_has_proxy_aware_prototype(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        lhs: Value,
        target_proto: &Value,
    ) -> Result<bool, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let current_handle = interp.scoped_value(scope, lhs);
            let target_handle = interp.scoped_value(scope, *target_proto);
            for hops in 0..object::PROTO_CHAIN_HARD_CAP {
                let current = interp.escape_scoped(current_handle);
                let next = interp.ordinary_get_prototype_value(stack, context, current, hops)?;
                interp.set_scoped(current_handle, next);
                let current = interp.escape_scoped(current_handle);
                if current.is_null() {
                    return Ok(false);
                }
                let target_proto = interp.escape_scoped(target_handle);
                if abstract_ops::same_value(&current, &target_proto, &interp.gc_heap) {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    /// The `[[Prototype]]` an Array exotic object inherits from: a
    /// per-instance override (a `class X extends Array` instance points
    /// at `X.prototype`) when present, otherwise the realm's
    /// %Array.prototype%. `null` for `extends null` is preserved.
    fn array_get_prototype_value(&mut self, arr: crate::array::JsArray) -> Result<Value, VmError> {
        Ok(self.array_prototype_value(arr))
    }

    pub(crate) fn get_own_property_descriptor_for_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        key: Option<&Value>,
    ) -> Result<Option<object::PropertyDescriptor>, CommittedValueError> {
        let key =
            self.to_property_key_sync(stack, context, key.cloned().unwrap_or(Value::undefined()))?;
        self.ordinary_get_own_property_descriptor_value(stack, Some(context), target, &key, 0)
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
        if abstract_ops::is_primitive(&value) {
            return primitive_to_property_key(value, &self.gc_heap)
                .map_err(CommittedValueError::JavaScript);
        }
        let primitive =
            self.to_primitive_sync(stack, context, value, abstract_ops::ToPrimitiveHint::String)?;
        primitive_to_property_key(primitive, &self.gc_heap).map_err(CommittedValueError::JavaScript)
    }

    /// §7.1.1 `ToPrimitive(value, hint)` — synchronous variant. See
    /// [`Self::to_property_key_sync`] for the rationale.
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_primitive_sync(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        value: Value,
        hint: abstract_ops::ToPrimitiveHint,
    ) -> Result<Value, CommittedValueError> {
        self.evaluate_to_primitive(stack, context, &value, hint)
    }

    pub(crate) fn enumerable_own_string_keys_for_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        hops: usize,
    ) -> Result<Vec<String>, CommittedValueError> {
        if hops >= object::PROTO_CHAIN_HARD_CAP {
            return Ok(Vec::new());
        }
        let target =
            self.with_handle_scope(|interp, scope| -> Result<Value, CommittedValueError> {
                let target = interp.scoped_value(scope, target);
                let current = interp.escape_scoped(target);
                interp.ensure_deferred_namespace_ready(stack, context, &current, true)?;
                Ok(interp.escape_scoped(target))
            })?;
        if target.as_proxy().is_some() {
            // The `ownKeys` and `getOwnPropertyDescriptor` traps run user code
            // that may collect: every use re-reads the rooted proxy, and trap
            // keys are copied out as strings before anything allocates.
            enum ProxyKeys {
                Names(Vec<String>),
                Target(Value),
            }
            let listed = self.with_handle_scope(
                |interp, scope| -> Result<ProxyKeys, CommittedValueError> {
                    let proxy_root = interp.scoped_value(scope, target);
                    let proxy = target
                        .as_proxy()
                        .ok_or(VmError::InvalidOperand)
                        .map_err(CommittedValueError::Fatal)?;
                    let trap_args: SmallVec<[Value; 8]> =
                        smallvec::smallvec![proxy.target(&interp.gc_heap)];
                    let trap_result = match interp.invoke_proxy_trap(
                        stack,
                        Some(context),
                        &proxy,
                        "ownKeys",
                        trap_args,
                    )? {
                        ProxyTrap::Trapped(v) => Some(v),
                        ProxyTrap::NoTrap { .. } => None,
                    };
                    let proxy = interp
                        .escape_scoped(proxy_root)
                        .as_proxy()
                        .ok_or(VmError::InvalidOperand)
                        .map_err(CommittedValueError::Fatal)?;
                    let names = match trap_result {
                        Some(v) if v.as_array().is_some() => {
                            let arr = v
                                .as_array()
                                .ok_or(VmError::InvalidOperand)
                                .map_err(CommittedValueError::Fatal)?;
                            crate::array::with_elements(arr, &interp.gc_heap, |elements| {
                                elements
                                    .iter()
                                    .filter_map(|key| key.as_string(&interp.gc_heap))
                                    .map(|name| name.to_key_spelling(&interp.gc_heap))
                                    .collect::<Vec<_>>()
                            })
                        }
                        Some(v) if !v.is_nullish() => {
                            return Err(CommittedValueError::JavaScript(interp.err_type(
                                ("Proxy ownKeys trap returned non-array".to_string()).into(),
                            )));
                        }
                        _ => return Ok(ProxyKeys::Target(proxy.target(&interp.gc_heap))),
                    };
                    let mut enumerable = Vec::new();
                    for name in names {
                        let current = interp.escape_scoped(proxy_root);
                        let desc = interp.ordinary_get_own_property_descriptor_value(
                            stack,
                            Some(context),
                            current,
                            &VmPropertyKey::OwnedString(name.clone()),
                            hops + 1,
                        )?;
                        if desc
                            .as_ref()
                            .is_some_and(object::PropertyDescriptor::enumerable)
                        {
                            enumerable.push(name);
                        }
                    }
                    Ok(ProxyKeys::Names(enumerable))
                },
            )?;
            return match listed {
                ProxyKeys::Names(names) => Ok(names),
                ProxyKeys::Target(inner) => {
                    self.enumerable_own_string_keys_for_value(stack, context, inner, hops + 1)
                }
            };
        }
        if let Some(obj) = target.as_object() {
            // §10.4.6 namespace enumerable string keys are its resolved
            // exported names (all enumerable). EnumerableOwnProperties
            // (§7.3.23) calls [[GetOwnProperty]] per key, so a name whose
            // binding is still uninitialized surfaces a TDZ ReferenceError
            // here (§10.4.6.5 step 7) rather than being silently listed.
            if object::module_namespace_env(obj, &self.gc_heap).is_some() {
                let names = self.module_namespace_export_names(obj);
                let mut out = Vec::with_capacity(names.len());
                for name in names {
                    let desc = self.ordinary_get_own_property_descriptor_value(
                        stack,
                        Some(context),
                        target,
                        &VmPropertyKey::OwnedString(name.clone()),
                        hops + 1,
                    )?;
                    if desc.is_some_and(|d| d.enumerable()) {
                        out.push(name);
                    }
                }
                return Ok(out);
            }
            let mut keys = Vec::new();
            if let Some(value) = object::string_data(obj, &self.gc_heap) {
                keys.extend((0..value.len()).map(|idx| idx.to_string()));
            }
            keys.extend(crate::object::with_properties(obj, &self.gc_heap, |p| {
                p.enumerable_keys().map(str::to_string).collect::<Vec<_>>()
            }));
            return Ok(keys);
        }
        if target.as_array().is_some() {
            // Key strings are copied out before the next allocation, and every
            // descriptor read starts from the rooted array: a collection inside
            // one may move it.
            return self.with_handle_scope(|interp, scope| {
                let target = interp.scoped_value(scope, target);
                let current = interp.escape_scoped(target);
                let names = interp
                    .own_property_keys_value(stack, context, &current)?
                    .iter()
                    .filter_map(|key| key.as_string(&interp.gc_heap))
                    .map(|name| name.to_key_spelling(&interp.gc_heap))
                    .collect::<Vec<_>>();
                let mut out = Vec::new();
                for key in names {
                    let current = interp.escape_scoped(target);
                    if let Some(desc) = interp.ordinary_get_own_property_descriptor_value(
                        stack,
                        Some(context),
                        current,
                        &VmPropertyKey::OwnedString(key.clone()),
                        hops + 1,
                    )? && desc.enumerable()
                    {
                        out.push(key);
                    }
                }
                Ok(out)
            });
        }
        // §23.2.3.* — a TypedArray's enumerable own string keys are its
        // canonical integer indices (all enumerable) in ascending order,
        // followed by any enumerable string-keyed expando properties.
        if let Some(t) = target.as_typed_array(&self.gc_heap) {
            let mut keys = Vec::new();
            if !t.buffer(&self.gc_heap).is_detached(&self.gc_heap) {
                let len = t.length(&self.gc_heap);
                keys.extend((0..len).map(|idx| idx.to_string()));
            }
            if let Some(bag) = t.expando(&self.gc_heap) {
                keys.extend(object::with_properties(bag, &self.gc_heap, |p| {
                    p.enumerable_keys().map(str::to_string).collect::<Vec<_>>()
                }));
            }
            return Ok(keys);
        }
        // §22.2 — a RegExp's only intrinsic own property (`lastIndex`) is
        // non-enumerable, so its enumerable own string keys are exactly the
        // enumerable string-keyed expando properties.
        if let Some(re) = target.as_regexp() {
            let mut keys = Vec::new();
            if let Some(bag) = re.expando(&self.gc_heap) {
                keys.extend(object::with_properties(bag, &self.gc_heap, |p| {
                    p.enumerable_keys().map(str::to_string).collect::<Vec<_>>()
                }));
            }
            return Ok(keys);
        }
        if target.is_map()
            || target.is_set()
            || target.is_weak_map()
            || target.is_weak_set()
            || target.is_generator()
            || target.is_iterator()
        {
            let mut keys = Vec::new();
            let bag = self
                .collection_expando(&target)
                .or_else(|| self.non_gc_exotic_user_props(&target));
            if let Some(bag) = bag {
                keys.extend(object::with_properties(bag, &self.gc_heap, |p| {
                    p.enumerable_keys().map(str::to_string).collect::<Vec<_>>()
                }));
            }
            return Ok(keys);
        }
        let fid = target.as_function().or_else(|| {
            target
                .as_closure(&self.gc_heap)
                .map(|c| c.cached_function_id)
        });
        if let Some(function_id) = fid {
            // Virtual `name`/`length` descriptors materialize values, which
            // allocates: the closure is re-read for every key.
            return self.with_handle_scope(|interp, scope| {
                let target_handle = interp.scoped_value(scope, target);
                let owner = target.as_closure(&interp.gc_heap);
                let keys = interp.ordinary_function_own_property_keys(context, owner, function_id);
                let mut out = Vec::with_capacity(keys.len());
                for key in keys {
                    let owner = interp
                        .escape_scoped(target_handle)
                        .as_closure(&interp.gc_heap);
                    if let Some(desc) = interp
                        .ordinary_function_own_property_descriptor(
                            Some(context),
                            owner,
                            function_id,
                            &key,
                        )
                        .map_err(CommittedValueError::JavaScript)?
                        && desc.enumerable()
                    {
                        out.push(key);
                    }
                }
                Ok(out)
            });
        }
        if let Some(native) = target.as_native_function() {
            return Ok(native
                .enumerable_own_property_keys(&self.gc_heap)
                .into_iter()
                .collect());
        }
        if let Some(bound) = target.as_bound_function() {
            return Ok(function_metadata::bound_enumerable_own_property_keys(
                &bound,
                &self.gc_heap,
            )
            .into_iter()
            .collect());
        }
        if target.is_temporal() || self.existing_expando(&target).is_some() {
            // Enumerable own string keys are exactly the enumerable
            // entries of the lazy expando bag, on a Temporal value and on
            // any other kind that keeps one (a collection, a promise, a
            // buffer, an Intl object…).
            let own_keys = self.own_property_keys_value(stack, context, &target)?;
            let mut out = Vec::new();
            for key_value in own_keys {
                let Some(name) = key_value.as_string(&self.gc_heap) else {
                    continue;
                };
                let key = name.to_key_spelling(&self.gc_heap);
                if let Some(desc) = self.ordinary_get_own_property_descriptor_value(
                    stack,
                    Some(context),
                    target,
                    &VmPropertyKey::OwnedString(key.clone()),
                    hops + 1,
                )? && desc.enumerable()
                {
                    out.push(key);
                }
            }
            return Ok(out);
        }
        // §10.2 a class constructor keeps its static members on a separate
        // object, so its own keys come from the constructor-aware walk. Without
        // this, `Object.keys` on a class answers nothing at all, even for a
        // plainly enumerable static assigned after the declaration.
        if let Some(class) = target.as_class_constructor() {
            let keys = self
                .class_constructor_own_property_keys(Some(context), class)
                .map_err(CommittedValueError::JavaScript)?;
            let mut out = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(descriptor) = self.ordinary_get_own_property_descriptor_value(
                    stack,
                    Some(context),
                    target,
                    &VmPropertyKey::OwnedString(key.clone()),
                    hops + 1,
                )? && descriptor.enumerable()
                {
                    out.push(key);
                }
            }
            return Ok(out);
        }
        Ok(Vec::new())
    }

    pub(crate) fn enumerable_for_in_string_keys_for_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
    ) -> Result<Vec<String>, CommittedValueError> {
        if target.is_nullish() {
            return Ok(Vec::new());
        }
        let target =
            self.with_handle_scope(|interp, scope| -> Result<Value, CommittedValueError> {
                let target = interp.scoped_value(scope, target);
                let current = interp.escape_scoped(target);
                interp.ensure_deferred_namespace_ready(stack, context, &current, true)?;
                Ok(interp.escape_scoped(target))
            })?;

        let mut current = target;
        let mut visited = BTreeSet::new();
        let mut out = Vec::new();

        // §14.7.5.9 ForIn/OfHeadEvaluation — `for (x in v)` enumerates
        // ToObject(v). A primitive has no enumerable own properties
        // except a String's index keys (its `length` is non-enumerable);
        // continue the prototype walk from the wrapper prototype rather
        // than letting [[GetPrototypeOf]] reject the primitive.
        if !current.is_object_type() {
            if let Some(s) = current.as_string(&self.gc_heap) {
                for idx in 0..s.len() {
                    let name = idx.to_string();
                    if visited.insert(name.clone()) {
                        out.push(name);
                    }
                }
            }
            match self.intrinsic_prototype_object_for(&current) {
                Some(proto) => current = Value::object(proto),
                None => return Ok(out),
            }
        }

        // Collecting keys, reading descriptors and walking prototypes can all
        // allocate and move the object being enumerated, so it and its key
        // list live in the handle scope and are re-read after each step.
        self.with_handle_scope(|interp, scope| -> Result<(), CommittedValueError> {
            let current_handle = interp.scoped_value(scope, current);
            for hops in 0..object::PROTO_CHAIN_HARD_CAP {
                let current = interp.escape_scoped(current_handle);
                if current.is_null() {
                    break;
                }
                let keys = interp.own_property_keys_value(stack, context, &current)?;
                let keys = keys
                    .into_iter()
                    .map(|key| interp.scoped_value(scope, key))
                    .collect::<Vec<_>>();
                for key in keys {
                    let key = interp.escape_scoped(key);
                    let Some(name) = key.as_string(&interp.gc_heap) else {
                        continue;
                    };
                    let name = name.to_key_spelling(&interp.gc_heap);
                    if !visited.insert(name.clone()) {
                        continue;
                    }

                    let key = VmPropertyKey::OwnedString(name.clone());
                    let current = interp.escape_scoped(current_handle);
                    let desc = interp.ordinary_get_own_property_descriptor_value(
                        stack,
                        Some(context),
                        current,
                        &key,
                        hops + 1,
                    )?;
                    if desc
                        .as_ref()
                        .is_some_and(object::PropertyDescriptor::enumerable)
                    {
                        out.push(name);
                    }
                }

                let current = interp.escape_scoped(current_handle);
                let next =
                    interp.ordinary_get_prototype_value(stack, context, current, hops + 1)?;
                interp.set_scoped(current_handle, next);
            }
            Ok(())
        })?;

        Ok(out)
    }
}

/// Every field of a complete descriptor as a partial one, so
/// §6.2.5.7 IsCompatiblePropertyDescriptor can consume the result of
/// §6.2.6.6 CompletePropertyDescriptor.
fn complete_descriptor_as_partial(
    desc: &object::PropertyDescriptor,
) -> object::PartialPropertyDescriptor {
    let mut partial = object::PartialPropertyDescriptor {
        value: None,
        writable: None,
        get: None,
        set: None,
        enumerable: Some(desc.enumerable()),
        configurable: Some(desc.configurable()),
    };
    match &desc.kind {
        object::DescriptorKind::Data { value } => {
            partial.value = Some(*value);
            partial.writable = Some(desc.writable());
        }
        object::DescriptorKind::Accessor { getter, setter } => {
            partial.get = Some(getter.unwrap_or_else(Value::undefined));
            partial.set = Some(setter.unwrap_or_else(Value::undefined));
        }
    }
    partial
}

/// §6.2.5.7 IsCompatiblePropertyDescriptor specialised to a target
/// descriptor and a partial incoming descriptor — without mutation.
/// Returns `true` when applying `incoming` against `target_desc` on
/// an extensible object would succeed under §10.1.6.3.
fn is_compatible_partial_descriptor(
    target_desc: &object::PropertyDescriptor,
    incoming: &object::PartialPropertyDescriptor,
    heap: &otter_gc::GcHeap,
) -> bool {
    let target_is_data = target_desc.is_data();
    if !target_desc.configurable() {
        if matches!(incoming.configurable, Some(true)) {
            return false;
        }
        if let Some(en) = incoming.enumerable
            && en != target_desc.enumerable()
        {
            return false;
        }
        if incoming.is_data() && !target_is_data {
            return false;
        }
        if incoming.is_accessor() && target_is_data {
            return false;
        }
        if target_is_data && incoming.is_data() && !target_desc.writable() {
            if matches!(incoming.writable, Some(true)) {
                return false;
            }
            if let (Some(in_v), object::DescriptorKind::Data { value: ex_v }) =
                (&incoming.value, &target_desc.kind)
                && !abstract_ops::same_value(ex_v, in_v, heap)
            {
                return false;
            }
        }
        if !target_is_data
            && incoming.is_accessor()
            && let object::DescriptorKind::Accessor {
                getter: ex_get,
                setter: ex_set,
            } = &target_desc.kind
        {
            if let Some(g) = &incoming.get {
                let normalised = if g.is_undefined() { None } else { Some(*g) };
                if !optional_value_eq_pair(ex_get, &normalised, heap) {
                    return false;
                }
            }
            if let Some(s) = &incoming.set {
                let normalised = if s.is_undefined() { None } else { Some(*s) };
                if !optional_value_eq_pair(ex_set, &normalised, heap) {
                    return false;
                }
            }
        }
    }
    true
}

fn optional_value_eq_pair(a: &Option<Value>, b: &Option<Value>, heap: &otter_gc::GcHeap) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => abstract_ops::same_value(x, y, heap),
        _ => false,
    }
}

/// SameValue restricted to PropertyKey-typed values (Strings and
/// Symbols). Used by §10.5.11 Proxy `ownKeys` invariant validation.
fn same_property_key(a: &Value, b: &Value, heap: &otter_gc::GcHeap) -> bool {
    if let (Some(x), Some(y)) = (a.as_string(heap), b.as_string(heap)) {
        return x.to_key_spelling(heap) == y.to_key_spelling(heap);
    }
    if let (Some(x), Some(y)) = (a.as_symbol(heap), b.as_symbol(heap)) {
        return x.ptr_eq(y);
    }
    false
}

/// Convert a PropertyKey-typed [`Value`] (String or Symbol) into a
/// [`VmPropertyKey`]. Caller is responsible for ensuring the value
/// actually holds a PropertyKey-typed entry; anything else is a
/// `TypeMismatch`.
fn property_key_from_value(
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
