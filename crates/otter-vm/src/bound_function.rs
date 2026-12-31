//! `BoundFunction` — runtime carrier for `Function.prototype.bind`.
//!
//! Each successful `f.bind(thisArg, ...prefix)` allocates a
//! [`BoundFunctionBody`] capturing the target callable, the bound
//! `this`, and a prefix of arguments. Subsequent calls dispatch
//! through the wrapper and forward to `target` with
//! `this = bound_this` and `prefix ++ caller_args` as the argument
//! list. Bound prefixes live in collector-owned fixed-layout value slabs.
//! Nested binds preserve the original wrapper chain and argument order.
//!
//! # Contents
//! - [`BoundFunctionBody`] — GC payload.
//! - [`BoundFunction`] — `Copy` wrapper handle.
//! - [`MetadataProperty`] — per-property state (Builtin
//!   / Deleted / Overridden) for the spec `name` and `length` slots.
//! - [`BOUND_FUNCTION_BODY_TYPE_TAG`] — GC body type tag.
//!
//! # Invariants
//! - The callable prefix has C layout; generated dispatch reads no Rust container.
//! - Bound argument slabs are immutable after publication and traced in place.
//! - Creation reads the receiver and prefix from the live bind argument window.
//! - A body owns nothing outside the heap: its builtin `name` is a heap
//!   string, so a startup image can carry it.
//!
//! # See also
//! - [`crate::value_slab`] — shared collector-owned argument storage.
//! - <https://tc39.es/ecma262/#sec-bound-function-exotic-objects>
//! - <https://tc39.es/ecma262/#sec-function.prototype.bind>

#![forbid(unsafe_code)]

use crate::handles::{HandleScope, Local};
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use otter_gc::raw::RawGc;

use crate::function_metadata;
use crate::function_metadata::MetadataProperty;
use crate::object::{self, JsObject};
use crate::{Interpreter, Value, VmError};

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`BoundFunctionBody`].
pub const BOUND_FUNCTION_BODY_TYPE_TAG: u8 = 0x1c;

/// GC-allocated storage for `Value::BoundFunction`. Constructed by
/// `Function.prototype.bind` and consumed by every call dispatch
/// path (`Op::Call`, `Op::CallWithThis`, `Op::CallMethodValue`).
#[repr(C)]
#[derive(Debug, Clone, otter_macros::Pelt)]
#[pelt(tag = BOUND_FUNCTION_BODY_TYPE_TAG, value_cell, image_scalars)]
pub struct BoundFunctionBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<BOUND_FUNCTION_BODY_TYPE_TAG>,
    /// Arguments prepended to the caller's argument list at every
    /// invocation. Null denotes an empty prefix.
    pub(crate) bound_args: crate::value_slab::ValueSlabHandle,
    /// Underlying callable, including another bound function.
    pub target: Value,
    /// The `this` value the bound call receives. Overrides any
    /// receiver the caller supplies.
    pub bound_this: Value,
    /// Bound function builtin `name`, computed once by `bind`.
    pub(crate) builtin_name: crate::string::JsString,
    /// Bound function builtin `length`, computed once by `bind`.
    pub(crate) builtin_length: Value,
    /// Own `name` metadata property state.
    pub(crate) name_property: MetadataProperty,
    /// Own `length` metadata property state.
    pub(crate) length_property: MetadataProperty,
    /// Ordinary own properties added after bind creation.
    pub(crate) own_properties: JsObject,
    /// Reflect.construct keeps this actual wrapper as its new.target owner.
    pub(crate) constructor_layouts: crate::constructor_layout::ConstructorLayout,
    /// §10.4.1 bound [[Prototype]]: `bind` copies the target's
    /// [[GetPrototypeOf]] result, and a later `Object.setPrototypeOf`
    /// lands here. A hole means the %Function.prototype% default; a
    /// stored `Value::null()` is an explicit null [[Prototype]].
    pub(crate) prototype_override: Value,
}

const _: () = assert!(size_of::<BoundFunctionBody>() == 104);

/// Byte offset of the target callable in [`BoundFunctionBody`]'s payload.
pub const BOUND_FUNCTION_BODY_TARGET_OFFSET: usize =
    std::mem::offset_of!(BoundFunctionBody, target);
/// Byte offset of the bound `this` in [`BoundFunctionBody`]'s payload.
pub const BOUND_FUNCTION_BODY_THIS_OFFSET: usize =
    std::mem::offset_of!(BoundFunctionBody, bound_this);
/// Byte offset of the compressed bound-argument slab handle (zero when the
/// prefix is empty) in [`BoundFunctionBody`]'s payload.
pub const BOUND_FUNCTION_BODY_ARGS_OFFSET: usize =
    std::mem::offset_of!(BoundFunctionBody, bound_args);

impl BoundFunctionBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.target, visitor);
        crate::code_liveness::visit_value(&self.bound_this, visitor);
        crate::code_liveness::visit_value(&self.prototype_override, visitor);
        for property in [&self.name_property, &self.length_property] {
            property.visit_function_ids(visitor);
        }
    }
}

/// Cheap-to-clone handle for [`BoundFunctionBody`].
#[repr(transparent)]
#[derive(Debug, Clone, Copy)]
pub struct BoundFunction {
    pub(crate) inner: otter_gc::Gc<BoundFunctionBody>,
}

impl BoundFunction {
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

    /// Raw handle used by root tracing and write barriers.
    #[must_use]
    pub(crate) fn raw(&self) -> RawGc {
        self.inner.raw()
    }

    /// Reinterpret a body handle as the public [`BoundFunction`]
    /// wrapper. Used by [`crate::value::Value::as_bound_function`]
    /// after a `GcHeader::type_tag` check has confirmed the body is a
    /// [`BoundFunctionBody`].
    #[inline]
    #[must_use]
    pub fn from_gc(inner: otter_gc::Gc<BoundFunctionBody>) -> Self {
        Self { inner }
    }

    /// Stable identity token.
    #[must_use]
    pub fn identity_addr(&self) -> *const () {
        self.inner.as_header_ptr() as *const ()
    }

    /// The stored [[Prototype]] override, if any (`Value::null()` is
    /// an explicit null [[Prototype]]).
    #[must_use]
    pub(crate) fn prototype_override(&self, heap: &otter_gc::GcHeap) -> Option<Value> {
        heap.read_payload(self.inner, |body| {
            (!body.prototype_override.is_hole()).then_some(body.prototype_override)
        })
    }

    /// Store the [[Prototype]] override.
    pub(crate) fn set_prototype_override(&self, heap: &mut otter_gc::GcHeap, proto: Value) {
        heap.store_field(self.inner, proto, |body| &mut body.prototype_override);
    }

    /// Identity comparison.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        self.inner == other.inner
    }

    /// Inspect [[BoundTargetFunction]] without visiting the argument slab.
    pub(crate) fn target(self, heap: &otter_gc::GcHeap) -> Value {
        heap.read_payload(self.inner, |body| body.target)
    }
}

/// SetFunctionName(F, targetName, "bound"): an ASCII name is assembled on the
/// stack, without an intermediate string.
fn bound_name(
    target_name: &str,
    heap: &mut otter_gc::GcHeap,
) -> Result<crate::string::JsString, otter_gc::OutOfMemory> {
    const PREFIX: &[u8] = b"bound ";
    let mut buffer = [0u8; 128];
    let length = PREFIX.len() + target_name.len();
    if target_name.is_ascii() && length <= buffer.len() {
        buffer[..PREFIX.len()].copy_from_slice(PREFIX);
        buffer[PREFIX.len()..length].copy_from_slice(target_name.as_bytes());
        return crate::string::JsString::from_latin1(&buffer[..length], heap);
    }
    crate::string::JsString::from_str(&format!("bound {target_name}"), heap)
}

impl Interpreter {
    /// The bind caller keeps its actuals published through the final slab
    /// allocation. Read bound this from that same window after collection.
    pub(crate) fn alloc_bound_function(
        &mut self,
        scope: &HandleScope,
        target: Local<'_>,
        args: crate::ValueWindow<'_>,
        metadata: function_metadata::BoundFunctionCreateMetadata<'_>,
        prototype: Option<Local<'_>>,
    ) -> Result<BoundFunction, VmError> {
        let name = bound_name(&metadata.target_name, &mut self.gc_heap)?;
        let name = self.scoped_value(scope, Value::string(name));
        let default_prototype = self.function_prototype_object().ok().map(Value::object);
        let prototype =
            prototype.filter(|value| Some(self.escape_scoped(*value)) != default_prototype);
        let own_properties =
            object::alloc_dictionary_object_with_roots(&mut self.gc_heap, &mut |_| {})?;
        let own_properties = self.scoped_value(scope, Value::object(own_properties));
        let bound_args =
            crate::value_slab::slab_from_rooted(&mut self.gc_heap, args.tail(1), &mut |_| {})?;
        let body = BoundFunctionBody {
            map: otter_gc::cell_map::TypeMap::NEW,
            target: self.escape_scoped(target),
            bound_this: args.argument(0),
            bound_args,
            builtin_name: self
                .escape_scoped(name)
                .as_string(&self.gc_heap)
                .expect("bound callable name"),
            builtin_length: Value::number(metadata.length),
            name_property: MetadataProperty::BUILTIN,
            length_property: MetadataProperty::BUILTIN,
            own_properties: self
                .escape_scoped(own_properties)
                .as_object()
                .expect("bound callable property bag"),
            prototype_override: prototype.map_or(Value::hole(), |value| self.escape_scoped(value)),
            constructor_layouts: crate::constructor_layout::ConstructorLayout::null(),
        };
        // The allocator traces the pending body, including its slab handle,
        // before publishing it. No allocation separates slab and body setup.
        Ok(BoundFunction {
            inner: self.gc_heap.alloc(body)?,
        })
    }
}
