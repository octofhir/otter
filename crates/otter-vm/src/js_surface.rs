//! Static JavaScript surface specs and mutator-bound builders.
//!
//! This module is the backend for JavaScript-visible
//! namespaces, functions, constructors, classes, accessors, and data
//! properties. Contributors describe exported names, arity, native
//! call targets, and attributes in static records; builders install
//! those records during a single mutator turn.
//!
//! # Contents
//! - [`Attr`] — explicit property attributes.
//! - [`PropertySpec`], [`MethodSpec`], [`AccessorSpec`],
//!   [`ConstructorSpec`], [`ClassSpec`], and [`NamespaceSpec`] —
//!   static surface records.
//! - [`ObjectBuilder`], [`ConstructorBuilder`], [`ClassBuilder`],
//!   and [`NamespaceBuilder`] — mutator-bound installers.
//!
//! # Invariants
//! - Spec records contain only static metadata and native call
//!   targets. They never contain `Gc<T>`, `Local<'gc, T>`, VM
//!   frames, or borrowed contexts.
//! - Builders are lifetime-bound to a mutable heap borrow and carry
//!   a raw-pointer marker so they remain `!Send + !Sync`.
//! - Native-context builders remain inside the context's registered runtime
//!   turn. Each allocating operation protects the receiver and reloads it
//!   even on failure. Rooted receivers reload directly into the builder.
//!   Sibling objects, callable cells and strings stay rooted through descriptor preparation.
//! - Every object store goes through [`crate::object`] descriptor
//!   APIs so write barriers fire; allocation failures remain typed.
//! - Realm string tags root their receiver, symbol and string through the
//!   same builder allocation and descriptor boundary.
//! - Static builtins use [`crate::NativeCall::Static`] by default;
//!   dynamic closures are opt-in for embedder state.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-property-attributes>
//! - <https://tc39.es/ecma262/#sec-ecmascript-function-objects>
//! - [JS surface builders](../../../docs/site/src/content/docs/extensions/js-surface-builders.md)

#![forbid(unsafe_code)]

use crate::heap_read::RootCurrent as _;
use otter_gc::raw::LocalTransfer as _;
use otter_gc::{GcHeap, HandleScope};
pub(crate) mod builtin;

use std::marker::PhantomData;

use crate::native_function::{NativeCall, NativeFunction};
use crate::number::NumberValue;
use crate::object::{self, JsObject, PropertyDescriptor, PropertyFlags};
use crate::{ClassConstructor, NativeCtx, Value};

/// Explicit JavaScript property attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Attr {
    /// `[[Writable]]`.
    pub writable: bool,
    /// `[[Enumerable]]`.
    pub enumerable: bool,
    /// `[[Configurable]]`.
    pub configurable: bool,
}

impl Attr {
    /// Build attributes from individual bits.
    #[must_use]
    pub const fn new(writable: bool, enumerable: bool, configurable: bool) -> Self {
        Self {
            writable,
            enumerable,
            configurable,
        }
    }

    /// Default ordinary data-property attributes.
    #[must_use]
    pub const fn data() -> Self {
        Self::new(true, true, true)
    }

    /// Standard builtin function attributes:
    /// writable/configurable and non-enumerable.
    #[must_use]
    pub const fn builtin_function() -> Self {
        Self::new(true, false, true)
    }

    /// Standard read-only builtin constant attributes:
    /// non-writable, non-enumerable, and non-configurable.
    #[must_use]
    pub const fn read_only() -> Self {
        Self::new(false, false, false)
    }

    /// Standard global binding attributes for writable builtin
    /// namespaces and constructors.
    #[must_use]
    pub const fn global_binding() -> Self {
        Self::new(true, false, true)
    }

    fn descriptor(self, value: Value) -> PropertyDescriptor {
        PropertyDescriptor {
            kind: object::DescriptorKind::Data { value },
            flags: self.to_flags(),
        }
    }

    /// Convert to the VM object-model flag representation.
    #[must_use]
    pub const fn to_flags(self) -> PropertyFlags {
        PropertyFlags::new(self.writable, self.enumerable, self.configurable)
    }
}

/// Static primitive value used by property/constant specs.
#[derive(Debug, Clone, Copy)]
pub enum ConstValue {
    /// JavaScript `undefined`.
    Undefined,
    /// JavaScript `null`.
    Null,
    /// JavaScript boolean.
    Boolean(bool),
    /// JavaScript number.
    Number(f64),
}

impl ConstValue {
    fn to_value(self) -> Value {
        match self {
            Self::Undefined => Value::undefined(),
            Self::Null => Value::null(),
            Self::Boolean(v) => Value::boolean(v),
            Self::Number(v) => Value::number(NumberValue::from_f64(v)),
        }
    }
}

/// Static data-property spec.
#[derive(Debug, Clone, Copy)]
pub struct PropertySpec {
    /// Exported JavaScript property name.
    pub name: &'static str,
    /// Stored value.
    pub value: ConstValue,
    /// Property attributes.
    pub attrs: Attr,
}

/// Static constant spec.
pub type ConstSpec = PropertySpec;

/// Static method spec.
#[derive(Debug, Clone)]
pub struct MethodSpec {
    /// Exported JavaScript property name.
    pub name: &'static str,
    /// ECMAScript `.length`.
    pub length: u8,
    /// Property attributes for the method property.
    pub attrs: Attr,
    /// Native call target.
    pub call: NativeCall,
}

/// Static accessor spec.
#[derive(Debug, Clone)]
pub struct AccessorSpec {
    /// Exported JavaScript property name.
    pub name: &'static str,
    /// Getter function name — `"get " + name` per §10.2.2 / §15.x so
    /// `Object.getOwnPropertyDescriptor(O, name).get.name` matches the
    /// spec-mandated `"get <name>"`.
    pub get_name: &'static str,
    /// Setter function name — `"set " + name`.
    pub set_name: &'static str,
    /// Getter call target, when present.
    pub get: Option<NativeCall>,
    /// Setter call target, when present.
    pub set: Option<NativeCall>,
    /// Accessor property attributes. `writable` is ignored.
    pub attrs: Attr,
}

/// Static constructor/prototype surface spec.
#[derive(Debug, Clone)]
pub struct ConstructorSpec {
    /// Exported constructor name.
    pub name: &'static str,
    /// ECMAScript constructor `.length`.
    pub length: u8,
    /// Constructor call target.
    pub call: NativeCall,
    /// Static constructor methods.
    pub static_methods: &'static [MethodSpec],
    /// Prototype methods.
    pub prototype_methods: &'static [MethodSpec],
    /// Global property attributes for the constructor binding.
    pub attrs: Attr,
}

/// Static class-shaped surface spec.
#[derive(Debug, Clone)]
pub struct ClassSpec {
    /// Constructor/prototype spec.
    pub constructor: ConstructorSpec,
    /// Prototype accessors.
    pub prototype_accessors: &'static [AccessorSpec],
}

/// Static namespace object spec.
#[derive(Debug, Clone)]
pub struct NamespaceSpec {
    /// Exported namespace/global name.
    pub name: &'static str,
    /// Static methods.
    pub methods: &'static [MethodSpec],
    /// Accessors.
    pub accessors: &'static [AccessorSpec],
    /// Constants/data properties.
    pub constants: &'static [ConstSpec],
    /// Global property attributes for installing this namespace.
    pub attrs: Attr,
}

/// Ordinary object under construction. The exclusive heap borrow prevents
/// collection between operations; allocating methods update the receiver.
pub struct ObjectBuilder<'rt> {
    heap: &'rt mut GcHeap,
    object: JsObject,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'rt> ObjectBuilder<'rt> {
    /// Allocate a fresh dictionary object.
    pub fn new(heap: &'rt mut GcHeap) -> Result<Self, otter_gc::OutOfMemory> {
        let object = object::alloc_dictionary_object_with_roots(heap, &mut |_| {})?;
        Ok(Self::from_object(heap, object))
    }

    /// Allocate in the native call's registered turn.
    pub fn new_in_ctx(ctx: &'rt mut NativeCtx<'_>) -> Result<Self, otter_gc::OutOfMemory> {
        let object = ctx.alloc_object()?;
        Ok(Self::from_object_in_ctx(ctx, object))
    }

    /// Bind an existing receiver in the native call's registered turn.
    pub fn from_object_in_ctx(ctx: &'rt mut NativeCtx<'_>, object: JsObject) -> Self {
        Self::from_object(ctx.heap_mut(), object)
    }

    /// Transfer the current receiver straight into the builder's moving slot.
    #[inline]
    pub(crate) fn from_local(
        heap: &'rt mut GcHeap,
        receiver: &otter_gc::Local<'_, object::ObjectBody>,
    ) -> Self {
        let mut builder = Self::from_object(heap, JsObject::null());
        receiver.store_into(builder.heap, &mut builder.object);
        builder
    }

    /// Bind an existing receiver without allocating.
    pub fn from_object(heap: &'rt mut GcHeap, object: JsObject) -> Self {
        Self {
            heap,
            object,
            _not_send_sync: PhantomData,
        }
    }

    fn define(
        &mut self,
        name: &'static str,
        descriptor: PropertyDescriptor,
    ) -> Result<&mut Self, JsSurfaceError> {
        if object::define_own_property_in_place(&mut self.object, self.heap, name, descriptor)? {
            Ok(self)
        } else {
            Err(JsSurfaceError::DefinePropertyFailed(name))
        }
    }

    /// Define a data property.
    pub fn property(
        &mut self,
        name: &'static str,
        value: Value,
        attrs: Attr,
    ) -> Result<&mut Self, JsSurfaceError> {
        self.define(name, attrs.descriptor(value))
    }

    /// Publish the current value of a sibling root after any preceding
    /// method, accessor or sidecar allocation.
    pub(crate) fn local_property<T: otter_gc::SafeTraceable>(
        &mut self,
        name: &'static str,
        source: &otter_gc::Local<'_, T>,
        attrs: Attr,
    ) -> Result<&mut Self, JsSurfaceError> {
        let descriptor = PropertyDescriptor::data_local(self.heap, source, attrs.to_flags());
        self.define(name, descriptor)
    }

    /// Attach a tag to a builtin's prototype after well-known symbols exist.
    pub fn tag_prototype(
        heap: &mut GcHeap,
        host: JsObject,
        name: &str,
        well_known: &crate::symbol::WellKnownSymbols,
        tag: &str,
    ) -> Result<(), JsSurfaceError> {
        if let Some(prototype) = builtin::constructor_prototype(heap, host, name)? {
            ObjectBuilder::from_object(heap, prototype).to_string_tag(well_known, tag)?;
        }
        Ok(())
    }

    /// Install the realm's standard namespace tag.
    pub fn to_string_tag(
        &mut self,
        well_known: &crate::symbol::WellKnownSymbols,
        tag: &str,
    ) -> Result<&mut Self, JsSurfaceError> {
        let value = object::with_rooted_receiver(&mut self.object, self.heap, |heap, _| {
            crate::JsString::from_str(tag, heap)
        })?;
        self.define_string_tag(well_known, value)
    }

    /// Share the tag string with a constructor name without allocating a second copy.
    pub(crate) fn define_string_tag(
        &mut self,
        well_known: &crate::symbol::WellKnownSymbols,
        value: crate::JsString,
    ) -> Result<&mut Self, JsSurfaceError> {
        let symbol = well_known.get(crate::symbol::WellKnown::ToStringTag);
        let descriptor = PropertyDescriptor::data(Value::string(value), false, false, true);
        let accepted = object::define_own_symbol_property_partial(
            &mut self.object,
            self.heap,
            symbol,
            object::PartialPropertyDescriptor::from_full(&descriptor),
        )?;
        if accepted {
            Ok(self)
        } else {
            Err(JsSurfaceError::DefinePropertyFailed("@@toStringTag"))
        }
    }

    /// Keep the receiver in the builder through sidecar allocation.
    pub(crate) fn constructor_native(
        &mut self,
        native: NativeFunction,
    ) -> Result<&mut Self, JsSurfaceError> {
        object::set_constructor_native(&mut self.object, self.heap, native)?;
        Ok(self)
    }

    /// Define a property from a static spec.
    pub fn property_from_spec(&mut self, spec: &PropertySpec) -> Result<&mut Self, JsSurfaceError> {
        self.property(spec.name, spec.value.to_value(), spec.attrs)
    }

    /// Define a native method.
    pub fn method(
        &mut self,
        name: &'static str,
        length: u8,
        call: NativeCall,
        attrs: Attr,
    ) -> Result<&mut Self, JsSurfaceError> {
        let native = object::with_rooted_receiver(&mut self.object, self.heap, |heap, _| {
            NativeFunction::from_call(heap, name, length, call)
        })?;
        self.property(name, Value::native_function(native), attrs)
    }

    /// Publish one well-known symbol method before allocating another.
    pub(crate) fn symbol_method(
        &mut self,
        symbols: &crate::symbol::WellKnownSymbols,
        symbol: crate::symbol::WellKnown,
        name: &'static str,
        length: u8,
        call: crate::native_function::NativeFastFn,
    ) -> Result<&mut Self, JsSurfaceError> {
        let native = object::with_rooted_receiver(&mut self.object, self.heap, |heap, _| {
            NativeFunction::new_static(heap, name, length, call)
        })?;
        let descriptor =
            PropertyDescriptor::data(Value::native_function(native), true, false, true);
        if !object::define_own_symbol_property_partial(
            &mut self.object,
            self.heap,
            symbols.get(symbol),
            object::PartialPropertyDescriptor::from_full(&descriptor),
        )? {
            return Err(JsSurfaceError::DefinePropertyFailed(name));
        }
        Ok(self)
    }

    /// Define a method from a static spec.
    pub fn method_from_spec(&mut self, spec: &MethodSpec) -> Result<&mut Self, JsSurfaceError> {
        self.method(spec.name, spec.length, spec.call.clone(), spec.attrs)
    }

    /// Install both halves as one descriptor. The getter may move while
    /// allocating the setter; the descriptor owns both from then on.
    pub fn accessor_from_spec(&mut self, spec: &AccessorSpec) -> Result<&mut Self, JsSurfaceError> {
        let descriptor = object::with_rooted_receiver(&mut self.object, self.heap, |heap, _| {
            let scope = HandleScope::new(heap.handle_stack());
            let get = spec
                .get
                .clone()
                .map(|call| NativeFunction::from_call(heap, spec.get_name, 0, call))
                .transpose()?
                .map(|f| scope.local(f.handle(), heap));
            let set = spec
                .set
                .clone()
                .map(|call| NativeFunction::from_call(heap, spec.set_name, 1, call))
                .transpose()?
                .map(Value::native_function);
            Ok::<_, otter_gc::OutOfMemory>(PropertyDescriptor::native_accessor(
                heap,
                get.as_ref(),
                set,
                spec.attrs.enumerable,
                spec.attrs.configurable,
            ))
        })?;
        self.define(spec.name, descriptor)
    }

    fn methods(&mut self, methods: &[MethodSpec]) -> Result<(), JsSurfaceError> {
        for method in methods {
            self.method_from_spec(method)?;
        }
        Ok(())
    }

    /// Finish object construction at the current location.
    #[must_use]
    pub fn build(self) -> JsObject {
        self.object
    }
}

impl crate::Interpreter {
    /// Define a host object's realm `@@toStringTag` through the rooted builder.
    pub fn define_to_string_tag(&mut self, value: Value, tag: &str) -> Result<(), JsSurfaceError> {
        let Some(object) = value.as_object() else {
            return Ok(());
        };
        let symbols = self.well_known_symbols().for_install();
        let mut builder = ObjectBuilder::from_object(&mut self.gc_heap, object);
        builder.to_string_tag(&symbols, tag)?;
        let _ = builder.build();
        Ok(())
    }
}

/// Mutator-bound builder for constructor-shaped objects.
pub struct ConstructorBuilder<'rt> {
    heap: &'rt mut GcHeap,
    spec: &'static ConstructorSpec,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'rt> ConstructorBuilder<'rt> {
    /// Start from a static constructor spec.
    pub fn from_spec(heap: &'rt mut GcHeap, spec: &'static ConstructorSpec) -> Self {
        Self {
            heap,
            spec,
            _not_send_sync: PhantomData,
        }
    }

    /// Install the callable and both method bags.
    pub fn build(self) -> Result<JsObject, JsSurfaceError> {
        let Self { heap, spec, .. } = self;
        let scope = HandleScope::new(heap.handle_stack());
        let mut prototype = ObjectBuilder::new(heap)?;
        prototype.methods(spec.prototype_methods)?;
        let prototype = scope.local(prototype.build(), heap);
        let mut ctor = ObjectBuilder::new(heap)?;
        let callable = object::with_rooted_receiver(&mut ctor.object, ctor.heap, |heap, _| {
            NativeFunction::from_call(heap, spec.name, spec.length, spec.call.clone())
        })?;
        ctor.property(
            "call",
            Value::native_function(callable),
            Attr::builtin_function(),
        )?;
        ctor.local_property("prototype", &prototype, Attr::data())?;
        ctor.methods(spec.static_methods)?;
        Ok(ctor.build())
    }
}

/// Mutator-bound builder for a class constructor.
pub struct ClassBuilder<'rt> {
    heap: &'rt mut GcHeap,
    spec: &'static ClassSpec,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'rt> ClassBuilder<'rt> {
    /// Start from a static class spec.
    pub fn from_spec(heap: &'rt mut GcHeap, spec: &'static ClassSpec) -> Self {
        Self {
            heap,
            spec,
            _not_send_sync: PhantomData,
        }
    }

    /// Publish the constructor backlink only after both method bags are ready.
    pub fn build(self) -> Result<Value, JsSurfaceError> {
        let Self { heap, spec, .. } = self;
        let scope = HandleScope::new(heap.handle_stack());
        let ctor = &spec.constructor;
        let mut statics = ObjectBuilder::new(heap)?;
        statics.methods(ctor.static_methods)?;
        let statics = scope.local(statics.build(), heap);
        let mut prototype = ObjectBuilder::new(heap)?;
        prototype.methods(ctor.prototype_methods)?;
        for accessor in spec.prototype_accessors {
            prototype.accessor_from_spec(accessor)?;
        }
        let prototype = scope.local(prototype.build(), heap);
        let callable = NativeFunction::from_call(heap, ctor.name, ctor.length, ctor.call.clone())?;
        let class = ClassConstructor::new(
            heap,
            Value::native_function(callable),
            prototype.for_store(heap),
            statics.for_store(heap),
            Value::UNDEFINED,
        )?;
        let class = scope.local(class.handle(), heap);
        ObjectBuilder::from_local(heap, &prototype).local_property(
            "constructor",
            &class,
            Attr::builtin_function(),
        )?;
        Ok(Value::from_local(heap, &class))
    }
}

/// A namespace uses the ordinary object builder for every descriptor.
pub struct NamespaceBuilder<'rt> {
    object: ObjectBuilder<'rt>,
    spec: &'static NamespaceSpec,
}

impl<'rt> NamespaceBuilder<'rt> {
    /// Allocate a namespace from a static spec.
    pub fn from_spec(
        heap: &'rt mut GcHeap,
        spec: &'static NamespaceSpec,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            object: ObjectBuilder::new(heap)?,
            spec,
        })
    }

    /// Allocate a namespace through a native context.
    pub fn from_spec_in_ctx(
        ctx: &'rt mut NativeCtx<'_>,
        spec: &'static NamespaceSpec,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            object: ObjectBuilder::new_in_ctx(ctx)?,
            spec,
        })
    }

    /// Install constants, methods and accessors in specification order.
    pub fn build(mut self) -> Result<JsObject, JsSurfaceError> {
        for property in self.spec.constants {
            self.object.property_from_spec(property)?;
        }
        self.object.methods(self.spec.methods)?;
        for accessor in self.spec.accessors {
            self.object.accessor_from_spec(accessor)?;
        }
        Ok(self.object.build())
    }

    /// Install a generated namespace while retaining the actual realm global.
    pub fn install_global(
        heap: &'rt mut GcHeap,
        global: JsObject,
        spec: &'static NamespaceSpec,
        link_object_prototype: bool,
    ) -> Result<(), JsSurfaceError> {
        let scope = HandleScope::new(heap.handle_stack());
        let global = scope.local(global, heap);
        let mut namespace = NamespaceBuilder::from_spec(heap, spec)?.build()?;
        if link_object_prototype
            && let Some(ctor) =
                object::get(global.for_store(heap), heap, "Object").and_then(|v| v.as_object())
            && let Some(proto) = object::get(ctor, heap, "prototype").and_then(|v| v.as_object())
            && !object::set_prototype(&mut namespace, heap, Some(proto))?
        {
            return Err(JsSurfaceError::DefinePropertyFailed("[[Prototype]]"));
        }
        crate::bootstrap::define_global_value(
            global.for_store(heap),
            heap,
            spec.name,
            Value::object(namespace),
        )
    }
}

/// JS surface builder failure.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum JsSurfaceError {
    /// GC allocation failed.
    #[error("out of memory while installing JS surface: {0}")]
    OutOfMemory(#[source] otter_gc::OutOfMemory),
    /// OrdinaryDefineOwnProperty rejected a descriptor.
    #[error("failed to define JS property {0}")]
    DefinePropertyFailed(&'static str),
}

impl From<otter_gc::OutOfMemory> for JsSurfaceError {
    fn from(error: otter_gc::OutOfMemory) -> Self {
        Self::OutOfMemory(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ValueWindow;
    use crate::{NativeError, native_function::NativeCallTarget};

    fn one(_: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(Value::number(NumberValue::from_i32(1)))
    }

    fn construct(_: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(Value::undefined())
    }

    static METHODS: &[MethodSpec] = &[MethodSpec {
        name: "one",
        length: 0,
        attrs: Attr::builtin_function(),
        call: NativeCall::Static(one),
    }];

    static CONSTANTS: &[ConstSpec] = &[ConstSpec {
        name: "PI",
        value: ConstValue::Number(3.0),
        attrs: Attr::read_only(),
    }];

    static SPEC: NamespaceSpec = NamespaceSpec {
        name: "Test",
        methods: METHODS,
        accessors: &[],
        constants: CONSTANTS,
        attrs: Attr::global_binding(),
    };

    static CLASS_STATIC_METHODS: &[MethodSpec] = &[MethodSpec {
        name: "from",
        length: 1,
        attrs: Attr::builtin_function(),
        call: NativeCall::Static(one),
    }];

    static CLASS_PROTOTYPE_METHODS: &[MethodSpec] = &[MethodSpec {
        name: "valueOf",
        length: 0,
        attrs: Attr::builtin_function(),
        call: NativeCall::Static(one),
    }];

    static CLASS_PROTOTYPE_ACCESSORS: &[AccessorSpec] = &[AccessorSpec {
        name: "answer",
        get_name: "get answer",
        set_name: "set answer",
        get: Some(NativeCall::Static(one)),
        set: Some(NativeCall::Static(construct)),
        attrs: Attr::new(false, false, true),
    }];

    static CLASS_SPEC: ClassSpec = ClassSpec {
        constructor: ConstructorSpec {
            name: "Widget",
            length: 1,
            call: NativeCall::Static(construct),
            static_methods: CLASS_STATIC_METHODS,
            prototype_methods: CLASS_PROTOTYPE_METHODS,
            attrs: Attr::global_binding(),
        },
        prototype_accessors: CLASS_PROTOTYPE_ACCESSORS,
    };

    static_assertions::assert_not_impl_any!(ObjectBuilder<'static>: Send, Sync);
    static_assertions::assert_not_impl_any!(NamespaceBuilder<'static>: Send, Sync);
    static_assertions::assert_not_impl_any!(ClassBuilder<'static>: Send, Sync);

    #[test]
    fn installs_static_attrs_and_static_native_call() {
        let mut heap = crate::object::fixture_heap();
        let ns = NamespaceBuilder::from_spec(&mut heap, &SPEC)
            .expect("builder")
            .build()
            .expect("build");

        let pi = object::get_own_descriptor(ns, &heap, "PI").expect("PI");
        assert!(!pi.writable());
        assert!(!pi.enumerable());
        assert!(!pi.configurable());

        let method = object::get(ns, &heap, "one").expect("one");
        let native = method
            .as_native_function()
            .expect("method should be native");
        assert!(native.is_static_call(&heap));
        assert_eq!(native.length(&heap), 0);
        assert!(matches!(
            native.call_target(&heap),
            NativeCallTarget::Static(_)
        ));
    }

    #[test]
    fn class_and_constructor_survive_moving_installs_at_every_stride() {
        for stride in 1..=16 {
            let mut heap = object::fixture_heap();
            heap.set_gc_stress(stride, false);
            let before = heap.gc_stats().minor_slot_updates;
            let class = ClassBuilder::from_spec(&mut heap, &CLASS_SPEC)
                .build()
                .unwrap();
            let proto = class.as_class_constructor().unwrap().prototype(&heap);
            assert_eq!(object::get(proto, &heap, "constructor"), Some(class));
            let backlink = object::get_own_descriptor(proto, &heap, "constructor").unwrap();
            assert_eq!(backlink.flags, Attr::builtin_function().to_flags());
            let accessor = object::get_own_descriptor(proto, &heap, "answer").unwrap();
            assert_eq!(
                accessor.flags,
                CLASS_PROTOTYPE_ACCESSORS[0].attrs.to_flags()
            );
            let object::DescriptorKind::Accessor {
                getter: Some(get),
                setter: Some(set),
            } = accessor.kind
            else {
                panic!("missing accessor pair at stride {stride}");
            };
            assert_eq!(
                get.as_native_function().unwrap().name_string(&heap),
                "get answer"
            );
            assert_eq!(
                set.as_native_function().unwrap().name_string(&heap),
                "set answer"
            );
            let ctor = ConstructorBuilder::from_spec(&mut heap, &CLASS_SPEC.constructor)
                .build()
                .unwrap();
            let call = object::get(ctor, &heap, "call")
                .unwrap()
                .as_native_function()
                .unwrap();
            assert_eq!(call.name_string(&heap), "Widget");
            let proto = object::get(ctor, &heap, "prototype")
                .unwrap()
                .as_object()
                .unwrap();
            assert!(
                object::get(proto, &heap, "valueOf")
                    .unwrap()
                    .as_native_function()
                    .is_some()
            );
            assert!(
                heap.gc_stats().minor_slot_updates > before,
                "stride {stride}"
            );
        }
    }

    #[test]
    fn class_builder_installs_spec_shaped_constructor_value() {
        let mut heap = crate::object::fixture_heap();
        let class = ClassBuilder::from_spec(&mut heap, &CLASS_SPEC)
            .build()
            .expect("build");
        let class = class
            .as_class_constructor()
            .expect("class builder should produce a class constructor value");

        let ctor = class
            .ctor(&heap)
            .as_native_function()
            .expect("class constructor should use a native function");
        assert!(ctor.is_static_call(&heap));
        assert_eq!(ctor.length(&heap), 1);

        let static_method = object::get(class.statics(&heap), &heap, "from")
            .expect("static method")
            .as_native_function()
            .expect("static method should be native");
        assert!(static_method.is_static_call(&heap));
        assert_eq!(static_method.length(&heap), 1);

        let proto_method = object::get(class.prototype(&heap), &heap, "valueOf")
            .expect("prototype method")
            .as_native_function()
            .expect("prototype method should be native");
        assert!(proto_method.is_static_call(&heap));
        assert_eq!(proto_method.length(&heap), 0);

        let constructor = object::get(class.prototype(&heap), &heap, "constructor")
            .expect("prototype constructor backlink");
        assert!(constructor.is_class_constructor());
        let accessor = object::get_own_descriptor(class.prototype(&heap), &heap, "answer")
            .expect("prototype accessor");
        assert!(accessor.is_accessor());
        assert!(!accessor.enumerable());
        assert!(accessor.configurable());
    }
}

#[cfg(test)]
mod tag_tests;
