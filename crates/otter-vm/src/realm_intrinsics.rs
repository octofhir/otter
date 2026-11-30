//! Typed per-realm intrinsic slots.
//!
//! The original `%Array.prototype.values%` callable is also retained for
//! arguments creation, the TypedArray constructors with `%TypedArray%`'s
//! `@@species` getter for TypedArraySpeciesCreate, and `%Promise%` with
//! `%Promise.prototype.then%` for the promise operations that must not observe
//! the global binding. The original Array, Boolean, Number, and Object
//! callables are retained for exact resolved-call feedback and
//! generation-owned proofs.
//!
//! Every well-known prototype that the
//! dispatch path looks up by name gets a dedicated slot. Bootstrap
//! runs once and caches the resolved handles; runtime lookups read
//! the slot directly instead of doing two `object::get()` calls
//! (global → ctor → prototype) on every call.
//!
//! # Contents
//! - [`Intrinsic`] — which prototype a slot holds.
//! - [`RealmIntrinsics`] — one nullable [`JsObject`] per [`Intrinsic`],
//!   plus a named accessor for each. Native-function-shaped constructors
//!   that are not on hot object-dispatch paths still resolve through
//!   `NativeFunction::own_property_descriptor`.
//! - Original Array and RegExp species getters and the RegExp constructor.
//! - Actual default-array prototype lookup through the retained realm owner.
//!
//! # Invariants
//! - Slots are populated by reading the `globalThis` graph **after**
//!   `BOOTSTRAP_ENTRIES` finishes running. Each slot is the null handle
//!   until populate runs.
//! - Absence is the null handle, not an `Option` discriminant. That keeps
//!   a slot a plain 32-bit cage offset, so the same address is writable by
//!   the collector rewriting a moved handle and by a snapshot restore
//!   writing a relocated one. The accessors still hand callers an
//!   `Option`.
//! - The dispatch path treats a null slot as a cache miss and falls back
//!   to the original string-lookup helper.
//! - Slots are traced as runtime roots so moving GC rewrites the cached
//!   handles in place.
//! - Canonical callable roots are populated once; mutable global and prototype
//!   properties never change their authority. Feedback stores only their kind.
//! - An array without an explicit prototype override belongs to the default
//!   realm, including while its owner is parked during a foreign-realm call.
//! - Canonical Array prototype classification reads an enduring object brand,
//!   so an escaped prototype keeps its Array identity after realm disposal.
//!
//! # See also
//! - `crate::jit::IntrinsicCallKind` owns the resolved-call kind contract.
//! - `crate::call_feedback` records actual callable identities.
//! - `crate::object_internal_ops` observes actual array prototypes.

use crate::gc_trace::{GcRootVisitor, GcTrace};
use crate::object::{self, JsObject};

/// Look up `<name>.prototype` on `globalThis`, accepting either a
/// plain JsObject constructor or a `NativeFunction` constructor.
/// `couch!`-emitted constructors are NativeFunctions; legacy
/// installers (currently only Function) still emit plain JsObjects.
fn resolve_prototype(
    global: JsObject,
    heap: &mut otter_gc::GcHeap,
    ctor_name: &'static str,
) -> Option<JsObject> {
    let value = object::get(global, heap, ctor_name)?;
    if let Some(ctor) = value.as_object() {
        object::get(ctor, heap, "prototype").and_then(|v| v.as_object())
    } else if let Some(native) = value.as_native_function() {
        native
            .own_property_descriptor(heap, "prototype")
            .ok()
            .flatten()
            .and_then(|d| match d.kind {
                crate::object::DescriptorKind::Data { value } => value.as_object(),
                _ => None,
            })
    } else {
        None
    }
}

/// Read an own species getter without invoking JavaScript. Bootstrap records
/// its callable identity and runtime guards compare the current descriptor.
pub(crate) fn own_species_getter(
    constructor: crate::native_function::NativeFunction,
    heap: &otter_gc::GcHeap,
) -> Option<crate::native_function::NativeFunction> {
    if constructor.raw().is_null() {
        return None;
    }
    let bag = constructor.own_properties_bag(heap);
    if bag.is_null() {
        return None;
    }
    match object::lookup_own_well_known_symbol(bag, heap, crate::symbol::WellKnown::Species) {
        object::PropertyLookup::Accessor {
            getter: Some(getter),
            ..
        } => getter.as_native_function(),
        _ => None,
    }
}

/// Number of [`crate::binary::TypedArrayKind`]s.
const TYPED_ARRAY_KINDS: usize = 12;

/// One cached realm prototype. The discriminant is the slot index, so the
/// slot order is the declaration order here and nowhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
#[allow(clippy::enum_variant_names)]
pub(crate) enum Intrinsic {
    /// `%Object.prototype%`.
    ObjectPrototype,
    /// `%Function.prototype%`.
    FunctionPrototype,
    /// `%Array.prototype%`.
    ArrayPrototype,
    /// `%Promise.prototype%`. Read through
    /// [`Intrinsic::from_constructor_name`] like the rest of the
    /// constructor-named slots.
    PromisePrototype,
    /// `%RegExp.prototype%`. Needed so the flag accessors (§22.2.6.x
    /// step 3a) can return `undefined` instead of throwing when invoked
    /// with the prototype itself as the `this` value.
    RegExpPrototype,
    /// `%Date.prototype%`. Internal clone/materialization paths use this
    /// canonical slot instead of consulting a mutable global constructor.
    DatePrototype,
    /// `%String.prototype%`. Lets a primitive-string method call resolve
    /// its builtin method through the shape-guarded own-data IC on this
    /// object instead of re-walking the constructor → prototype chain
    /// every call.
    StringPrototype,
    /// `%Number.prototype%`, for the same primitive-method IC on numbers.
    NumberPrototype,
    /// `%Map.prototype%`. Lets `map.get/set/has/delete` on an ordinary Map
    /// dispatch the builtin directly once the slot is confirmed pristine,
    /// skipping the per-call method-resolution walk and the native bridge.
    MapPrototype,
    /// `%Set.prototype%`, for the same direct dispatch of
    /// `set.add/has/delete`.
    SetPrototype,
    /// `%Boolean.prototype%`.
    BooleanPrototype,
    /// `%Symbol.prototype%`.
    SymbolPrototype,
    /// `%BigInt.prototype%`.
    BigIntPrototype,
    /// `%WeakMap.prototype%`.
    WeakMapPrototype,
    /// `%WeakSet.prototype%`.
    WeakSetPrototype,
    /// `%WeakRef.prototype%`.
    WeakRefPrototype,
    /// `%FinalizationRegistry.prototype%`.
    FinalizationRegistryPrototype,
    /// `%ArrayBuffer.prototype%`.
    ArrayBufferPrototype,
    /// `%SharedArrayBuffer.prototype%`.
    SharedArrayBufferPrototype,
    /// `%DataView.prototype%`.
    DataViewPrototype,
    /// `%Iterator.prototype%`.
    IteratorPrototype,
    /// `%Int8Array.prototype%`.
    Int8ArrayPrototype,
    /// `%Uint8Array.prototype%`.
    Uint8ArrayPrototype,
    /// `%Uint8ClampedArray.prototype%`.
    Uint8ClampedArrayPrototype,
    /// `%Int16Array.prototype%`.
    Int16ArrayPrototype,
    /// `%Uint16Array.prototype%`.
    Uint16ArrayPrototype,
    /// `%Int32Array.prototype%`.
    Int32ArrayPrototype,
    /// `%Uint32Array.prototype%`.
    Uint32ArrayPrototype,
    /// `%Float16Array.prototype%`.
    Float16ArrayPrototype,
    /// `%Float32Array.prototype%`.
    Float32ArrayPrototype,
    /// `%Float64Array.prototype%`.
    Float64ArrayPrototype,
    /// `%BigInt64Array.prototype%`.
    BigInt64ArrayPrototype,
    /// `%BigUint64Array.prototype%`.
    BigUint64ArrayPrototype,
}

impl Intrinsic {
    /// Every slot, in slot order.
    pub(crate) const ALL: [Self; Self::COUNT] = [
        Self::ObjectPrototype,
        Self::FunctionPrototype,
        Self::ArrayPrototype,
        Self::PromisePrototype,
        Self::RegExpPrototype,
        Self::DatePrototype,
        Self::StringPrototype,
        Self::NumberPrototype,
        Self::MapPrototype,
        Self::SetPrototype,
        Self::BooleanPrototype,
        Self::SymbolPrototype,
        Self::BigIntPrototype,
        Self::WeakMapPrototype,
        Self::WeakSetPrototype,
        Self::WeakRefPrototype,
        Self::FinalizationRegistryPrototype,
        Self::ArrayBufferPrototype,
        Self::SharedArrayBufferPrototype,
        Self::DataViewPrototype,
        Self::IteratorPrototype,
        Self::Int8ArrayPrototype,
        Self::Uint8ArrayPrototype,
        Self::Uint8ClampedArrayPrototype,
        Self::Int16ArrayPrototype,
        Self::Uint16ArrayPrototype,
        Self::Int32ArrayPrototype,
        Self::Uint32ArrayPrototype,
        Self::Float16ArrayPrototype,
        Self::Float32ArrayPrototype,
        Self::Float64ArrayPrototype,
        Self::BigInt64ArrayPrototype,
        Self::BigUint64ArrayPrototype,
    ];

    /// Number of slots.
    pub(crate) const COUNT: usize = 33;

    /// Global constructor whose `.prototype` fills this slot.
    const fn constructor_name(self) -> &'static str {
        match self {
            Self::ObjectPrototype => "Object",
            Self::FunctionPrototype => "Function",
            Self::ArrayPrototype => "Array",
            Self::PromisePrototype => "Promise",
            Self::RegExpPrototype => "RegExp",
            Self::DatePrototype => "Date",
            Self::StringPrototype => "String",
            Self::NumberPrototype => "Number",
            Self::MapPrototype => "Map",
            Self::SetPrototype => "Set",
            Self::BooleanPrototype => "Boolean",
            Self::SymbolPrototype => "Symbol",
            Self::BigIntPrototype => "BigInt",
            Self::WeakMapPrototype => "WeakMap",
            Self::WeakSetPrototype => "WeakSet",
            Self::WeakRefPrototype => "WeakRef",
            Self::FinalizationRegistryPrototype => "FinalizationRegistry",
            Self::ArrayBufferPrototype => "ArrayBuffer",
            Self::SharedArrayBufferPrototype => "SharedArrayBuffer",
            Self::DataViewPrototype => "DataView",
            Self::IteratorPrototype => "Iterator",
            Self::Int8ArrayPrototype => "Int8Array",
            Self::Uint8ArrayPrototype => "Uint8Array",
            Self::Uint8ClampedArrayPrototype => "Uint8ClampedArray",
            Self::Int16ArrayPrototype => "Int16Array",
            Self::Uint16ArrayPrototype => "Uint16Array",
            Self::Int32ArrayPrototype => "Int32Array",
            Self::Uint32ArrayPrototype => "Uint32Array",
            Self::Float16ArrayPrototype => "Float16Array",
            Self::Float32ArrayPrototype => "Float32Array",
            Self::Float64ArrayPrototype => "Float64Array",
            Self::BigInt64ArrayPrototype => "BigInt64Array",
            Self::BigUint64ArrayPrototype => "BigUint64Array",
        }
    }

    /// The prototype slot of a TypedArray kind's constructor.
    pub(crate) const fn typed_array_prototype(kind: crate::binary::TypedArrayKind) -> Self {
        use crate::binary::TypedArrayKind as Kind;
        match kind {
            Kind::Int8 => Self::Int8ArrayPrototype,
            Kind::Uint8 => Self::Uint8ArrayPrototype,
            Kind::Uint8Clamped => Self::Uint8ClampedArrayPrototype,
            Kind::Int16 => Self::Int16ArrayPrototype,
            Kind::Uint16 => Self::Uint16ArrayPrototype,
            Kind::Int32 => Self::Int32ArrayPrototype,
            Kind::Uint32 => Self::Uint32ArrayPrototype,
            Kind::Float16 => Self::Float16ArrayPrototype,
            Kind::Float32 => Self::Float32ArrayPrototype,
            Kind::Float64 => Self::Float64ArrayPrototype,
            Kind::BigInt64 => Self::BigInt64ArrayPrototype,
            Kind::BigUint64 => Self::BigUint64ArrayPrototype,
        }
    }

    /// The slot whose `.prototype` a global constructor name fills, if
    /// the registry caches one. Lets every
    /// `OrdinaryCreateFromConstructor`-style lookup read the realm's
    /// intrinsic instead of the mutable global binding, which user code
    /// can replace.
    pub(crate) fn from_constructor_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|slot| slot.constructor_name() == name)
    }
}

/// Resolved well-known prototype handles for one realm.
///
/// A slot is the null handle until bootstrap fills it. The accessors
/// below map that back to `None`.
#[derive(Debug, Clone)]
pub(crate) struct RealmIntrinsics {
    slots: [JsObject; Intrinsic::COUNT],
    array_values: crate::native_function::NativeFunction,
    /// `%Promise%`, independent of the mutable global binding.
    promise: crate::native_function::NativeFunction,
    /// `%Promise.prototype.then%`, independent of mutable properties.
    promise_then: crate::native_function::NativeFunction,
    /// The original callable of every intrinsic call kind, by kind.
    callables: [crate::native_function::NativeFunction; crate::IntrinsicCallKind::COUNT],
    /// `%Int8Array%` … `%Float16Array%`, by [`crate::binary::TypedArrayKind`].
    typed_array_constructors: [crate::native_function::NativeFunction; TYPED_ARRAY_KINDS],
    /// Realm-owned callables used to prove ArraySpeciesCreate and RegExp split.
    pub(crate) array_species: crate::native_function::NativeFunction,
    pub(crate) regexp_species: crate::native_function::NativeFunction,
    pub(crate) regexp_constructor: crate::native_function::NativeFunction,
    /// The original `get %TypedArray%[@@species]`.
    typed_array_species: crate::native_function::NativeFunction,
    /// The accessor pair of every unmapped arguments object's `callee`:
    /// `%ThrowTypeError%` as getter and setter. The property is
    /// non-configurable, so the pair never changes and one cell serves all.
    restricted_callee: otter_gc::Gc<crate::object::AccessorCellBody>,
    /// Whether this realm's `%RegExp.prototype%` is built-in, while proven.
    pub(crate) regexp_protocol: Option<crate::regexp_fast::RegExpProtocolProof>,
    /// Whether this realm's `%Promise.prototype%` is built-in, while proven.
    pub(crate) promise_protocol: Option<crate::promise_protocol::PromiseProtocolProof>,
    /// Which iteration reads have built-in answers in this realm, while proven.
    pub(crate) iteration: crate::iteration_protocol::IterationProofs,
    /// Whether this realm's `%Object.prototype%` answers the conversion reads
    /// with its built-ins, while proven.
    pub(crate) object_conversion: Option<crate::conversion_protocol::ObjectConversionProof>,
    /// CreateIteratorResultObject's hidden class: `%Object.prototype%`, then
    /// `value`, then `done`.
    pub(crate) iterator_result: Option<crate::ObjectLayout>,
}

impl Default for RealmIntrinsics {
    fn default() -> Self {
        Self {
            slots: [JsObject::null(); Intrinsic::COUNT],
            array_values: crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null()),
            promise: crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null()),
            promise_then: crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null()),
            callables: [crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null());
                crate::IntrinsicCallKind::COUNT],
            typed_array_constructors: [crate::native_function::NativeFunction::from_gc(
                otter_gc::Gc::null(),
            ); TYPED_ARRAY_KINDS],
            array_species: crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null()),
            regexp_species: crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null()),
            regexp_constructor: crate::native_function::NativeFunction::from_gc(
                otter_gc::Gc::null(),
            ),
            typed_array_species: crate::native_function::NativeFunction::from_gc(
                otter_gc::Gc::null(),
            ),
            restricted_callee: otter_gc::Gc::null(),
            regexp_protocol: None,
            promise_protocol: None,
            iteration: crate::iteration_protocol::IterationProofs::default(),
            object_conversion: None,
            iterator_result: None,
        }
    }
}

/// Emit one accessor per slot, so call sites keep reading a named
/// prototype rather than indexing an array.
macro_rules! intrinsic_accessors {
    ($($method:ident => $variant:ident,)*) => {
        /// The global constructor name of a non-method intrinsic call kind.
fn kind_constructor_name(kind: crate::IntrinsicCallKind) -> &'static str {
    match kind {
        crate::IntrinsicCallKind::Array => "Array",
        crate::IntrinsicCallKind::Boolean => "Boolean",
        crate::IntrinsicCallKind::Number => "Number",
        _ => "Object",
    }
}

impl RealmIntrinsics {
            $(
                #[doc = concat!("Cached `", stringify!($variant), "`, or `None` before bootstrap fills it.")]
                #[must_use]
                pub(crate) fn $method(&self) -> Option<JsObject> {
                    self.get(Intrinsic::$variant)
                }
            )*
        }
    };
}

intrinsic_accessors! {
    object_prototype => ObjectPrototype,
    function_prototype => FunctionPrototype,
    array_prototype => ArrayPrototype,
    regexp_prototype => RegExpPrototype,
    date_prototype => DatePrototype,
    string_prototype => StringPrototype,
    number_prototype => NumberPrototype,
    map_prototype => MapPrototype,
    set_prototype => SetPrototype,
}

impl RealmIntrinsics {
    /// Original `%Array.prototype.values%`, independent of mutable properties.
    pub(crate) fn array_values(&self) -> Option<crate::Value> {
        (!self.array_values.raw().is_null())
            .then(|| crate::Value::native_function(self.array_values))
    }

    /// Original `%Promise%`.
    pub(crate) fn promise(&self) -> Option<crate::native_function::NativeFunction> {
        (!self.promise.raw().is_null()).then_some(self.promise)
    }

    /// Original `%Promise.prototype.then%`.
    pub(crate) fn promise_then(&self) -> Option<crate::native_function::NativeFunction> {
        (!self.promise_then.raw().is_null()).then_some(self.promise_then)
    }

    fn callable_slot(
        &self,
        kind: crate::IntrinsicCallKind,
    ) -> &crate::native_function::NativeFunction {
        &self.callables[kind as usize]
    }

    /// The original constructor of a TypedArray kind, independent of the
    /// mutable global binding.
    pub(crate) fn typed_array_constructor(
        &self,
        kind: crate::binary::TypedArrayKind,
    ) -> Option<crate::native_function::NativeFunction> {
        let constructor = *self.typed_array_constructors.get(kind as usize)?;
        (!constructor.raw().is_null()).then_some(constructor)
    }

    /// The original `get %TypedArray%[@@species]`.
    pub(crate) fn typed_array_species_getter(
        &self,
    ) -> Option<crate::native_function::NativeFunction> {
        (!self.typed_array_species.raw().is_null()).then_some(self.typed_array_species)
    }

    /// The shared `callee` accessor cell of unmapped arguments objects, once
    /// built.
    pub(crate) fn restricted_callee(&self) -> Option<crate::Value> {
        (!self.restricted_callee.raw().is_null())
            .then(|| crate::Value::from_object_gc(self.restricted_callee.raw()))
    }

    pub(crate) fn set_restricted_callee(
        &mut self,
        cell: otter_gc::Gc<crate::object::AccessorCellBody>,
    ) {
        self.restricted_callee = cell;
    }

    /// Original canonical callable, independent of mutable global properties.
    pub(crate) fn callable(
        &self,
        kind: crate::IntrinsicCallKind,
    ) -> Option<crate::native_function::NativeFunction> {
        let callable = *self.callable_slot(kind);
        (!callable.raw().is_null()).then_some(callable)
    }

    /// Read one slot, mapping the null handle to `None`.
    #[must_use]
    pub(crate) fn get(&self, slot: Intrinsic) -> Option<JsObject> {
        let handle = self.slots[slot as usize];
        (!handle.is_null()).then_some(handle)
    }

    /// Populate every slot by walking `global_this`. Called once at the
    /// end of `build_global_this_impl` after every `BuiltinIntrinsic`
    /// has run.
    pub(crate) fn populate(&mut self, heap: &mut otter_gc::GcHeap, global: JsObject) {
        for slot in Intrinsic::ALL {
            self.slots[slot as usize] = resolve_prototype(global, heap, slot.constructor_name())
                .unwrap_or_else(JsObject::null);
        }
        self.array_values = self
            .array_prototype()
            .and_then(|prototype| object::get(prototype, heap, "values"))
            .and_then(|value| value.as_native_function())
            .unwrap_or_else(|| {
                crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null())
            });
        let callable = |heap: &mut otter_gc::GcHeap, name| {
            object::get(global, heap, name)
                .and_then(|value| value.as_native_function())
                .unwrap_or_else(|| {
                    crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null())
                })
        };
        self.promise = callable(heap, "Promise");
        self.promise_then = self
            .get(Intrinsic::PromisePrototype)
            .and_then(|prototype| object::get(prototype, heap, "then"))
            .and_then(|value| value.as_native_function())
            .unwrap_or_else(|| {
                crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null())
            });
        let (regexp_prototype, string_prototype) =
            (self.regexp_prototype(), self.string_prototype());
        let reflect = object::get(global, heap, "Reflect").and_then(|value| value.as_object());
        let array_prototype = self.array_prototype();
        for (index, constructor) in self.typed_array_constructors.iter_mut().enumerate() {
            if let Some(kind) = crate::binary::TypedArrayKind::from_u32(index as u32) {
                *constructor = callable(heap, kind.name());
            }
        }
        let null_native = || crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null());
        self.regexp_constructor = callable(heap, "RegExp");
        self.regexp_species =
            own_species_getter(self.regexp_constructor, heap).unwrap_or_else(null_native);
        self.typed_array_species = self
            .typed_array_constructor(crate::binary::TypedArrayKind::Uint8)
            .and_then(|uint8| uint8.prototype_override(heap))
            .and_then(|parent| parent.as_native_function())
            .and_then(|parent| own_species_getter(parent, heap))
            .unwrap_or_else(null_native);
        for kind in crate::IntrinsicCallKind::ALL {
            self.callables[kind as usize] = match kind.method_home() {
                None => callable(heap, kind_constructor_name(kind)),
                Some((home, name)) => {
                    let prototype = match home {
                        crate::jit::MethodHome::ArrayPrototype => array_prototype,
                        crate::jit::MethodHome::RegExpPrototype => regexp_prototype,
                        crate::jit::MethodHome::StringPrototype => string_prototype,
                        crate::jit::MethodHome::Reflect => reflect,
                    };
                    prototype
                        .and_then(|prototype| object::get(prototype, heap, name))
                        .and_then(|value| value.as_native_function())
                        .unwrap_or_else(|| {
                            crate::native_function::NativeFunction::from_gc(otter_gc::Gc::null())
                        })
                }
            };
        }
        self.array_species = self
            .callable(crate::IntrinsicCallKind::Array)
            .and_then(|array| own_species_getter(array, heap))
            .unwrap_or_else(null_native);
    }

    /// Visit every slot address, filled or not.
    ///
    /// Unlike [`Self::trace_roots`] this does not skip empties: the walk
    /// has a fixed length and a fixed order, which is what lets a
    /// snapshot capture the slots into a list and write them back in the
    /// same order.
    pub(crate) fn visit_slots(&self, visitor: &mut GcRootVisitor<'_>) {
        for handle in &self.slots {
            let p = handle as *const JsObject as *mut otter_gc::raw::RawGc;
            visitor(p);
        }
        self.array_values.trace_gc_roots(visitor);
        self.promise.trace_gc_roots(visitor);
        self.promise_then.trace_gc_roots(visitor);
        for callable in &self.callables {
            callable.trace_gc_roots(visitor);
        }
        for constructor in &self.typed_array_constructors {
            constructor.trace_gc_roots(visitor);
        }
        self.typed_array_species.trace_gc_roots(visitor);
        self.array_species.trace_gc_roots(visitor);
        self.regexp_species.trace_gc_roots(visitor);
        self.regexp_constructor.trace_gc_roots(visitor);
        visitor(
            std::ptr::from_ref(&self.restricted_callee)
                .cast_mut()
                .cast(),
        );
    }

    /// Trace cached prototype handles as root slots.
    pub(crate) fn trace_roots(&self, visitor: &mut GcRootVisitor<'_>) {
        for handle in &self.slots {
            if !handle.is_null() {
                handle.trace_gc_roots(visitor);
            }
        }
        for native in [&self.array_values, &self.promise, &self.promise_then] {
            if !native.raw().is_null() {
                native.trace_gc_roots(visitor);
            }
        }
        for kind in crate::IntrinsicCallKind::ALL {
            let slot = self.callable_slot(kind);
            if !slot.raw().is_null() {
                slot.trace_gc_roots(visitor);
            }
        }
        for native in self.typed_array_constructors.iter().chain([
            &self.typed_array_species,
            &self.array_species,
            &self.regexp_species,
            &self.regexp_constructor,
        ]) {
            if !native.raw().is_null() {
                native.trace_gc_roots(visitor);
            }
        }
        if !self.restricted_callee.raw().is_null() {
            visitor(
                std::ptr::from_ref(&self.restricted_callee)
                    .cast_mut()
                    .cast(),
            );
        }
    }

    /// All slots empty?
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.slots.iter().all(|handle| handle.is_null())
            && self.array_values.raw().is_null()
            && self.promise.raw().is_null()
            && self.promise_then.raw().is_null()
            && crate::IntrinsicCallKind::ALL
                .into_iter()
                .all(|kind| self.callable(kind).is_none())
    }
}

impl crate::Interpreter {
    /// Default-realm roots remain owned by the active or parked realm state.
    fn default_realm_intrinsics(&self) -> Option<&RealmIntrinsics> {
        if self.active_realm_id == 0 {
            Some(&self.realm_intrinsics)
        } else {
            self.extra_realms
                .iter()
                .find(|realm| realm.id == 0)
                .map(|realm| &realm.realm_intrinsics)
        }
    }

    /// A bare Array has the default realm's prototype, regardless of the caller.
    pub(crate) fn default_array_prototype(&self) -> Option<JsObject> {
        self.default_realm_intrinsics()?.array_prototype()
    }

    /// Actual Array prototype, including an explicit null or subclass override.
    pub(crate) fn array_prototype_value(&self, array: crate::array::JsArray) -> crate::Value {
        crate::array::prototype_override(array, &self.gc_heap).unwrap_or_else(|| {
            self.default_array_prototype()
                .map(crate::Value::object)
                .unwrap_or_else(crate::Value::null)
        })
    }

    /// `%Array.prototype%` retains Array identity for the object's lifetime.
    pub(crate) fn is_array_prototype_object(&self, object: JsObject) -> bool {
        object::is_array_prototype(object, &self.gc_heap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Interpreter;
    use crate::runtime_state::RuntimeState;

    fn collect_minor_with_runtime_roots(interp: &mut Interpreter) {
        let mut roots = Vec::new();
        RuntimeState::new(interp).trace_roots(otter_gc::RootSet::All, &mut |slot| roots.push(slot));
        interp
            .gc_heap_mut()
            .collect_minor_with_roots(&mut |visitor| {
                for &slot in &roots {
                    visitor(slot);
                }
            })
            .expect("minor GC");
    }

    #[test]
    fn bootstrap_populates_well_known_slots() {
        let interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let slots = &interp.realm_intrinsics();
        assert!(
            slots.object_prototype().is_some(),
            "Object.prototype cached"
        );
        assert!(
            slots.function_prototype().is_some(),
            "Function.prototype cached"
        );
        assert!(slots.array_prototype().is_some(), "Array.prototype cached");
        assert!(
            slots.get(Intrinsic::PromisePrototype).is_some(),
            "Promise.prototype cached"
        );
    }

    #[test]
    fn species_guards_use_the_original_getter_object_after_collection() {
        let mut vm = Interpreter::new().unwrap();
        collect_minor_with_runtime_roots(&mut vm);
        assert!(vm.regexp_species_is_builtin());
        let original = vm.realm_intrinsics.regexp_species;
        let other = vm.realm_intrinsics.array_species;
        assert!(!other.raw().is_null());
        assert!(!original.ptr_eq(&other));
        for restore_original in [false, true] {
            let regexp = vm.realm_intrinsics.regexp_constructor;
            let species = vm.well_known_symbols.get(crate::symbol::WellKnown::Species);
            let getter = if restore_original {
                vm.realm_intrinsics.regexp_species
            } else {
                vm.realm_intrinsics.array_species
            };
            assert!(
                regexp
                    .define_own_symbol_property(
                        &mut vm.gc_heap,
                        species,
                        crate::object::PartialPropertyDescriptor {
                            get: Some(crate::Value::native_function(getter)),
                            ..Default::default()
                        },
                    )
                    .unwrap()
            );
            assert_eq!(vm.regexp_species_is_builtin(), restore_original);
        }
    }

    #[test]
    fn every_slot_is_visited_even_when_empty() {
        let empty = RealmIntrinsics::default();
        let mut visited = 0usize;
        empty.visit_slots(&mut |_| visited += 1);
        assert_eq!(
            visited,
            Intrinsic::COUNT
                + 3
                + crate::IntrinsicCallKind::ALL.len()
                + empty.typed_array_constructors.len()
                + 5,
            "a fixed-shape walk must not depend on which slots are filled"
        );
        let mut traced = 0usize;
        empty.trace_roots(&mut |_| traced += 1);
        assert_eq!(traced, 0, "the collector still skips empty slots");
    }

    #[test]
    fn slot_matches_string_lookup_for_object_prototype() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let slot_proto = interp.realm_intrinsics().object_prototype().unwrap();
        let global = *interp.global_this();
        let walked = resolve_prototype(global, &mut interp.gc_heap, "Object").unwrap();
        assert_eq!(
            slot_proto, walked,
            "RealmIntrinsics slot must point at the same %Object.prototype% \
             that the global-walk resolves"
        );
    }

    #[test]
    fn slot_matches_string_lookup_for_function_prototype() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let slot_proto = interp.realm_intrinsics().function_prototype().unwrap();
        let global = *interp.global_this();
        let walked = resolve_prototype(global, &mut interp.gc_heap, "Function").unwrap();
        assert_eq!(
            slot_proto, walked,
            "RealmIntrinsics slot must point at the same %Function.prototype% \
             that the global-walk resolves"
        );
    }

    #[test]
    fn slots_are_forwarded_by_minor_gc() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let global = *interp.global_this();

        collect_minor_with_runtime_roots(&mut interp);

        let object_slot = interp.realm_intrinsics().object_prototype().unwrap();
        let function_slot = interp.realm_intrinsics().function_prototype().unwrap();
        let array_slot = interp.realm_intrinsics().array_prototype().unwrap();
        let promise_slot = interp
            .realm_intrinsics()
            .get(Intrinsic::PromisePrototype)
            .unwrap();
        assert_eq!(
            object_slot,
            resolve_prototype(global, &mut interp.gc_heap, "Object").unwrap(),
            "Object.prototype cache must be forwarded with globalThis"
        );
        assert_eq!(
            function_slot,
            resolve_prototype(global, &mut interp.gc_heap, "Function").unwrap(),
            "Function.prototype cache must be forwarded with globalThis"
        );
        assert_eq!(
            array_slot,
            resolve_prototype(global, &mut interp.gc_heap, "Array").unwrap(),
            "Array.prototype cache must be forwarded with globalThis"
        );
        assert_eq!(
            promise_slot,
            resolve_prototype(global, &mut interp.gc_heap, "Promise").unwrap(),
            "Promise.prototype cache must be forwarded with globalThis"
        );

        let mut obj = interp
            .alloc_host_object_with_roots(&mut [], &mut [])
            .expect("alloc object after scavenge");
        let cached_proto = interp.object_prototype_object_opt().unwrap();
        assert!(
            crate::object::set_prototype(&mut obj, interp.gc_heap_mut(), Some(cached_proto))
                .expect("forwarded prototype transition")
        );
        assert_eq!(
            crate::object::prototype(obj, interp.gc_heap()),
            Some(object_slot),
            "new objects must receive the forwarded cached Object.prototype"
        );
    }

    #[test]
    fn canonical_callable_roots_are_actual_slots_rewritten_by_moving_collection() {
        fn native(
            _ctx: &mut crate::NativeCtx<'_>,
            _args: crate::ValueWindow<'_>,
        ) -> Result<crate::Value, crate::NativeError> {
            Ok(crate::Value::undefined())
        }
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        vm.gc_heap.set_gc_stress(0, false);
        vm.with_runtime_roots(|vm| {
            let names: [&str; crate::IntrinsicCallKind::COUNT] = [
                "array-root",
                "boolean-root",
                "number-root",
                "object-root",
                "regexp-exec-root",
                "regexp-test-root",
                "string-replace-root",
                "string-split-root",
                "string-match-root",
                "string-search-root",
                "reflect-apply-root",
                "array-splice-root",
                "array-slice-root",
            ];
            for (kind, name) in crate::IntrinsicCallKind::ALL.into_iter().zip(names) {
                let callable = crate::native_function::NativeFunction::new_static(
                    &mut vm.gc_heap,
                    name,
                    0,
                    native,
                )?;
                vm.realm_intrinsics.callables[kind as usize] = callable;
            }
            Ok::<_, crate::VmError>(())
        })
        .expect("young canonical root fixtures");
        let old = crate::IntrinsicCallKind::ALL
            .map(|kind| vm.realm_intrinsics.callable(kind).unwrap().raw());
        let mut addresses = Vec::new();
        vm.realm_intrinsics
            .trace_roots(&mut |slot| addresses.push(slot));
        for kind in crate::IntrinsicCallKind::ALL {
            assert!(addresses.contains(
                &(vm.realm_intrinsics.callable_slot(kind) as *const _ as *mut otter_gc::raw::RawGc)
            ));
        }
        collect_minor_with_runtime_roots(&mut vm);
        for (kind, before) in crate::IntrinsicCallKind::ALL.into_iter().zip(old) {
            let callable = vm.realm_intrinsics.callable(kind).unwrap();
            assert_ne!(callable.raw(), before, "root {kind:?} really moved");
            let value = crate::Value::native_function(callable);
            assert_eq!(
                vm.native_call_target(value),
                Some(crate::feedback::OrdinaryCallTarget::Intrinsic(kind))
            );
            assert_eq!(
                vm.native_construct_target(value),
                Some(crate::feedback::OrdinaryCallTarget::Intrinsic(kind))
            );
        }
    }

    #[test]
    fn default_is_empty() {
        let slots = RealmIntrinsics::default();
        assert!(slots.is_empty(), "default RealmIntrinsics has no slots");
    }
}
