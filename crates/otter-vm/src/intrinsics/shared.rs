//! Shared rooted primitives for intrinsic installers and constructor helpers.
//!
//! These are the small, value-rooted allocation / native-function /
//! global-property primitives that the per-intrinsic installers
//! compose. They live here (not in `bootstrap.rs`) so the registry
//! file stays focused on entry-list bookkeeping.
//!
//! # Contents
//! - Root-aware object and static-native allocation for bootstrap installers.
//! - Descriptor helpers for intrinsic properties and globals.
//! - Shared constructor helpers used at native-call boundaries.
//!
//! # Invariants
//! - Every value crossing an installer allocation is present in the supplied
//!   root set and reloaded after a moving collection.
//! - Observable VM failures cross the native boundary through the canonical
//!   error mapper so an exact pending JavaScript throw is preserved.
//! - Constructor helpers receive execution state through `NativeCtx`; they do
//!   not discover an active stack through ambient pointers or registries.
//!
//! # See also
//! - [`crate::runtime_cx::NativeScope`]
//! - [`crate::js_surface`]

#![forbid(unsafe_code)]

use crate::js_surface::{Attr, JsSurfaceError, ObjectBuilder};
use crate::object::{self, JsObject, PropertyDescriptor};
use crate::{NativeCtx, NativeError, Value, VmGetOutcome, VmPropertyKey, descriptor_value};

/// Allocate a static function with borrowed pending values.
pub fn native_static_with_value_roots(
    heap: &mut otter_gc::GcHeap,
    name: &'static str,
    length: u8,
    call: crate::native_function::NativeFastFn,
    value_roots: &mut [&mut Value],
) -> Result<crate::native_function::NativeFunction, otter_gc::OutOfMemory> {
    let mut external_visit = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
        for value in value_roots.iter_mut() {
            value.trace_value_slot_mut(visitor);
        }
    };
    crate::native_function::NativeFunction::new_static_with_roots(
        heap,
        name,
        length,
        call,
        &mut external_visit,
    )
}

/// Resolve `new.target.prototype` for a native constructor — used by
/// every builtin whose `[[Construct]]` allocates via
/// `OrdinaryCreateFromConstructor`.
pub(crate) fn native_new_target_prototype(
    ctx: &mut NativeCtx<'_>,
    name: &'static str,
) -> Result<Option<Value>, NativeError> {
    let Some(new_target) = ctx.new_target().cloned() else {
        return Ok(None);
    };
    if ctx.constructs_itself() {
        return Ok(None);
    }
    let exec = ctx.execution_context().cloned();
    ctx.scope(|mut scope| {
        let new_target = scope.value(new_target);
        let proto = if let Some(exec) = exec {
            let key = VmPropertyKey::String("prototype");
            let receiver = scope.raw(new_target);
            match scope.with_turn_parts(|interp, stack| {
                interp
                    .ordinary_get_value(stack, Some(&exec), receiver, receiver, &key, 0)
                    .map_err(|error| error.into_native(interp, name))
            })? {
                VmGetOutcome::Value(value) => Some(scope.value(value)),
                VmGetOutcome::InvokeGetter { getter } => {
                    let getter = scope.value(getter);
                    let result = scope.call(getter, new_target, &[])?;
                    Some(result)
                }
            }
        } else {
            let new_target_raw = scope.raw(new_target);
            let value = if let Some(class) = new_target_raw.as_class_constructor() {
                Some(Value::object(class.prototype(scope.context().heap())))
            } else if let Some(obj) = new_target_raw.as_object() {
                object::get(obj, scope.context().heap(), "prototype")
            } else if let Some(native) = new_target_raw.as_native_function() {
                native
                    .own_property_descriptor(scope.context().heap_mut(), "prototype")
                    .map_err(|err| NativeError::TypeError {
                        name,
                        reason: err.to_string(),
                    })?
                    .map(|descriptor| descriptor_value(&descriptor))
            } else {
                None
            };
            value.map(|value| scope.value(value))
        };
        let resolved = proto.and_then(|proto| {
            let raw = scope.raw(proto);
            (raw.is_object_type() || raw.is_proxy()).then_some(proto)
        });
        if resolved.is_none() {
            // §10.1.13 OrdinaryCreateFromConstructor step 3 falls back to
            // GetFunctionRealm(newTarget)'s intrinsic — and §7.3.25 throws
            // for a revoked proxy constructor before any realm resolves.
            let mut current = scope.raw(new_target);
            loop {
                if let Some(proxy) = current.as_proxy() {
                    if proxy.is_revoked(scope.context().heap()) {
                        return Err(NativeError::TypeError {
                            name,
                            reason: "cannot get the function realm of a revoked proxy".to_string(),
                        });
                    }
                    current = proxy.target(scope.context().heap());
                    continue;
                }
                if let Some(bound) = current.as_bound_function() {
                    let (target, _, _) = bound.parts(scope.context().heap());
                    current = target;
                    continue;
                }
                break;
            }
        }
        Ok(resolved.map(|proto| scope.finish(proto)))
    })
}

/// Install an empty global with a fresh prototype slot.
pub(crate) fn install_placeholder(
    name: &'static str,
    heap: &mut otter_gc::GcHeap,
    global: JsObject,
) -> Result<(), JsSurfaceError> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let global = scope.local(global);
    let prototype = scope.local(ObjectBuilder::new(heap)?.build());
    let mut builder = ObjectBuilder::new(heap)?;
    builder.property("prototype", Value::object(prototype.get()), Attr::data())?;
    let placeholder = builder.build();
    define_global(global.get(), heap, name, Value::object(placeholder))
}

/// Install `name = value` on `global` with the standard
/// writable / non-enumerable / configurable global-binding attributes.
pub(crate) fn define_global(
    global: JsObject,
    heap: &mut otter_gc::GcHeap,
    name: &'static str,
    value: Value,
) -> Result<(), JsSurfaceError> {
    let descriptor = PropertyDescriptor::data(
        value,
        Attr::global_binding().writable,
        Attr::global_binding().enumerable,
        Attr::global_binding().configurable,
    );
    if !object::define_own_property(global, heap, name, descriptor)? {
        return Err(JsSurfaceError::DefinePropertyFailed(name));
    }
    Ok(())
}

/// Convenience wrapper around [`define_global`] for installer call sites.
///
/// `pub` because the `holt!` / `couch!` / `lodge!` macros expand
/// their generated `install` bodies to call this helper from outside
/// `otter-vm`. Hand-written installers inside the crate keep using
/// it through the `bootstrap::` re-export.
pub fn define_global_value(
    global: JsObject,
    heap: &mut otter_gc::GcHeap,
    name: &'static str,
    value: Value,
) -> Result<(), JsSurfaceError> {
    define_global(global, heap, name, value)
}
