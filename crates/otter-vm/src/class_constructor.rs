//! `ClassConstructor` — runtime carrier for `class C { … }`.
//!
//! Each class declaration / expression evaluates to a
//! [`ClassConstructor`] value: a `Copy` 4-byte wrapper over a
//! `Gc<ClassConstructorBody>`. The body holds the callable that runs
//! for `new C(...)` / `super(...)`, the instance prototype every
//! `new C(...)` inherits from, and the static-side object that owns
//! `C.foo` static methods and chains through `extends` for static
//! inheritance.
//!
//! # Contents
//! - [`ClassConstructorBody`] — GC payload (callable + prototype +
//!   statics + constructor prototype).
//! - [`ClassConstructor`] — `Copy` wrapper handle.
//! - [`CLASS_CONSTRUCTOR_BODY_TYPE_TAG`] — type-tag byte stored in the
//!   GC header for runtime discrimination.
//!
//! # Invariants
//! - The pending body traces its own inputs during allocation. Callers keep
//!   the resulting class in a typed local until a traced owner takes over.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-class-definitions>
//! - <https://tc39.es/ecma262/#sec-runtime-semantics-classdefinitionevaluation>

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use otter_gc::raw::RawGc;
use otter_macros::Pelt;

use crate::Value;
use crate::object::JsObject;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ClassConstructorBody`].
pub const CLASS_CONSTRUCTOR_BODY_TYPE_TAG: u8 = 0x1f;

/// GC-allocated payload backing every [`Value::ClassConstructor`].
/// Holds the callable, the instance prototype, and the static-side
/// object the class exposes.
#[derive(Debug, Pelt)]
#[pelt(tag = CLASS_CONSTRUCTOR_BODY_TYPE_TAG, value_cell, image_scalars)]
#[repr(C)]
pub struct ClassConstructorBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<CLASS_CONSTRUCTOR_BODY_TYPE_TAG>,
    /// Receiver layouts belong to the wrapper, not its callable template.
    pub(crate) constructor_layouts: crate::constructor_layout::ConstructorLayout,
    /// The actual callable (`Value::Function` / `Value::Closure` /
    /// `Value::NativeFunction`) the runtime invokes for `new C(...)`
    /// or `super(...)`. Constructed by the compiler's class-lowering
    /// pass.
    pub ctor: Value,
    /// `C.prototype` — every instance built by `new C(...)` inherits
    /// from this object, and instance methods live here.
    pub prototype: JsObject,
    /// Static side: own static methods/properties live here, and when
    /// `class D extends C` the static object's `[[Prototype]]` chains
    /// to `C`'s static object so static inheritance just falls out of
    /// the existing prototype walker.
    pub statics: JsObject,
    /// The constructor's own [[Prototype]] identity — the parent
    /// class value for `class D extends C`, `undefined` for a base
    /// class or `extends null`
    /// (= %Function.prototype% semantics). The statics object's own
    /// prototype keeps the parallel walk-able chain; this slot
    /// preserves identity for getPrototypeOf / super-base checks.
    pub ctor_proto: Value,
}

impl ClassConstructorBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.ctor, visitor);
        crate::code_liveness::visit_value(&self.ctor_proto, visitor);
    }
}

/// Byte offset of the traced exact-constructor family head.
pub(crate) const CLASS_CONSTRUCTOR_BODY_LAYOUTS_OFFSET: usize =
    std::mem::offset_of!(ClassConstructorBody, constructor_layouts);

/// Byte offset of the underlying callable in [`ClassConstructorBody`].
pub const CLASS_CONSTRUCTOR_BODY_CTOR_OFFSET: usize =
    std::mem::offset_of!(ClassConstructorBody, ctor);
/// Byte offset of the live instance prototype in [`ClassConstructorBody`].
pub const CLASS_CONSTRUCTOR_BODY_PROTOTYPE_OFFSET: usize =
    std::mem::offset_of!(ClassConstructorBody, prototype);
/// Byte offset of the compressed statics object in [`ClassConstructorBody`].
pub const CLASS_CONSTRUCTOR_BODY_STATICS_OFFSET: usize =
    std::mem::offset_of!(ClassConstructorBody, statics);
/// Byte offset of the live superclass identity in [`ClassConstructorBody`].
pub const CLASS_CONSTRUCTOR_BODY_CTOR_PROTO_OFFSET: usize =
    std::mem::offset_of!(ClassConstructorBody, ctor_proto);

/// Cheap-to-clone class-constructor handle. Wraps a
/// `Gc<ClassConstructorBody>` so `Value::ClassConstructor` stays a
/// 4-byte payload and the underlying body is GC-managed.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
pub struct ClassConstructor {
    inner: otter_gc::Gc<ClassConstructorBody>,
}

impl ClassConstructor {
    /// Traced family head of this exact constructor object.
    pub(crate) fn constructor_layouts(
        self,
        heap: &otter_gc::GcHeap,
    ) -> crate::constructor_layout::ConstructorLayout {
        heap.read_payload(self.inner, |body| body.constructor_layouts)
    }
    pub(crate) fn set_constructor_layouts(
        self,
        heap: &mut otter_gc::GcHeap,
        layouts: crate::constructor_layout::ConstructorLayout,
    ) {
        heap.store_field(self.inner, layouts, |body| &mut body.constructor_layouts);
    }

    /// Allocate the complete class, including any parent, in one traced body.
    pub(crate) fn new(
        heap: &mut otter_gc::GcHeap,
        ctor: Value,
        prototype: JsObject,
        statics: JsObject,
        ctor_proto: Value,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let inner = heap.alloc(ClassConstructorBody {
            map: otter_gc::cell_map::TypeMap::NEW,
            ctor,
            prototype,
            statics,
            ctor_proto,
            constructor_layouts: crate::constructor_layout::ConstructorLayout::null(),
        })?;
        Ok(Self { inner })
    }

    pub(crate) fn handle(self) -> otter_gc::Gc<ClassConstructorBody> {
        self.inner
    }

    /// Read the constructor's own [[Prototype]] identity slot.
    /// `undefined` means base class (%Function.prototype%).
    #[inline]
    #[must_use]
    pub fn ctor_proto(self, heap: &otter_gc::GcHeap) -> Value {
        heap.read_payload(self.inner, |body| body.ctor_proto)
    }

    /// Write the constructor's [[Prototype]] identity slot.
    #[inline]
    pub fn set_ctor_proto(self, heap: &mut otter_gc::GcHeap, proto: Value) {
        heap.store_field(self.inner, proto, |body| &mut body.ctor_proto);
    }

    /// Identity comparison — `===` follows the GC handle's
    /// 32-bit-offset equality.
    #[inline]
    #[must_use]
    pub fn ptr_eq(self, other: Self) -> bool {
        self.inner == other.inner
    }

    /// Read the underlying callable (Function / Closure / native).
    #[inline]
    #[must_use]
    pub fn ctor(self, heap: &otter_gc::GcHeap) -> Value {
        heap.read_payload(self.inner, |body| body.ctor)
    }

    /// Read `C.prototype`.
    #[inline]
    #[must_use]
    pub fn prototype(self, heap: &otter_gc::GcHeap) -> JsObject {
        heap.read_payload(self.inner, |body| body.prototype)
    }

    /// Read the static-side object.
    #[inline]
    #[must_use]
    pub fn statics(self, heap: &otter_gc::GcHeap) -> JsObject {
        heap.read_payload(self.inner, |body| body.statics)
    }

    /// GC root — used by VM tracing roots when a class constructor
    /// sits in a register or environment slot.
    #[doc(hidden)]
    #[inline]
    pub fn raw(self) -> RawGc {
        self.inner.raw()
    }

    /// Reinterpret a body handle as the public [`ClassConstructor`]
    /// wrapper. Used by [`crate::value::Value::as_class_constructor`]
    /// after a `GcHeader::type_tag` check has confirmed the body is a
    /// [`ClassConstructorBody`].
    #[inline]
    #[must_use]
    pub fn from_gc(inner: otter_gc::Gc<ClassConstructorBody>) -> Self {
        Self { inner }
    }
}
