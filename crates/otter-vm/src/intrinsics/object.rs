//! Canonical Object constructor, primitive wrappers and prototype installation.
//!
//! # Contents
//! - Static constructor and prototype specifications through `couch!`.
//! - Object call/construct semantics and rooted primitive wrapper allocation.
//! - Rooted installation of the `__proto__` getter/setter pair.
//!
//! # Invariants
//! - The ordinary accessor builder retains the receiver and getter while
//!   allocating the setter, then publishes one complete descriptor.
//! - Primitive boxing and active-constructor identity use traced realm
//!   intrinsics, independently of mutable global constructor bindings.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-object-constructor>

#![forbid(unsafe_code)]

use crate::ValueWindow;
use crate::js_surface::JsSurfaceError;
use crate::object::JsObject;
use crate::{NativeCtx, NativeError, Value, object_statics};

otter_macros::couch! {
    name = "Object",
    feature = CORE,
    constructor = (length = 1, call = object_ctor_call, ordinary_receiver = true),
    static_method_specs = [object_statics::OBJECT_STATIC_METHODS],
    prototype = {
        method_specs = [object_statics::OBJECT_PROTOTYPE_METHODS],
    },
    post_install = install_proto_proto_accessor,
}

/// Install the Annex B accessor after the ordinary prototype methods.
fn install_proto_proto_accessor(
    heap: &mut otter_gc::GcHeap,
    _global: JsObject,
    ctor: crate::native_function::NativeFunction,
) -> Result<(), JsSurfaceError> {
    let Some(crate::object::DescriptorKind::Data { value }) = ctor
        .own_property_descriptor(heap, "prototype")?
        .map(|d| d.kind)
    else {
        return Ok(());
    };
    let Some(prototype) = value.as_object() else {
        return Ok(());
    };
    crate::ObjectBuilder::from_object(heap, prototype).accessor_from_spec(
        &crate::AccessorSpec {
            name: "__proto__",
            get_name: "get __proto__",
            set_name: "set __proto__",
            get: Some(crate::NativeCall::Static(
                object_statics::native_prototype_proto_get,
            )),
            set: Some(crate::NativeCall::Static(
                object_statics::native_prototype_proto_set,
            )),
            attrs: crate::Attr::builtin_function(),
        },
    )?;
    Ok(())
}

/// §20.1.1.1 Object ( [ value ] ).
///
/// 1. If `NewTarget` is neither `undefined` nor the active `Object`
///    function, return `OrdinaryCreateFromConstructor(NewTarget,
///    %Object.prototype%)` (subclass path — `class C extends Object {}`).
/// 2. If `value` is `undefined` or `null`, return
///    `OrdinaryObjectCreate(%Object.prototype%)`.
/// 3. Return `! ToObject(value)`.
///
/// <https://tc39.es/ecma262/#sec-object-value>
fn object_ctor_call(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    // §20.1.1.1 step 1 — when `NewTarget` is neither undefined nor
    // the active `Object` function (i.e. `class C extends Object {};
    // new C(...)`), the dispatcher has already produced `this` via
    // `OrdinaryCreateFromConstructor(NewTarget, "%Object.prototype%")`
    // and we hand it back unchanged. Self-construction (`new
    // Object(value)`) falls through to steps 2–3 so primitive
    // arguments get wrapped in their `%X.prototype%` body instead of
    // being silently dropped.
    if ctx.is_construct_call() && !new_target_is_self(ctx) {
        return Ok(*ctx.this_value());
    }
    let first_is_nullish = args.first().is_none_or(|v| v.is_nullish());
    if first_is_nullish {
        return ctx.scope(|mut scope| {
            let object = scope.object()?;
            Ok(scope.finish(object))
        });
    }
    let Some(value) = args.first() else {
        unreachable!("first_is_nullish covers None path");
    };
    // §7.1.18 ToObject — wrap a primitive with its %X.prototype% and
    // the matching internal data slot. Object-typed operands fall
    // through and return unchanged.
    let v = *value;
    // The wrapped heap primitive is re-read from the rooted value after the
    // wrapper allocation, which can move it.
    if let Some(b) = v.as_boolean() {
        return wrap_primitive(
            ctx,
            crate::realm_intrinsics::Intrinsic::BooleanPrototype,
            v,
            |obj, heap, _| crate::object::set_boolean_data(obj, heap, b),
        );
    }
    if let Some(n) = v.as_number() {
        return wrap_primitive(
            ctx,
            crate::realm_intrinsics::Intrinsic::NumberPrototype,
            v,
            |obj, heap, _| crate::object::set_number_data(obj, heap, n),
        );
    }
    if v.as_string(ctx.heap()).is_some() {
        return wrap_primitive(
            ctx,
            crate::realm_intrinsics::Intrinsic::StringPrototype,
            v,
            |obj, heap, value| {
                let s = value.as_string(heap).expect("rooted string primitive");
                crate::object::set_string_data(obj, heap, s)
            },
        );
    }
    if v.as_symbol(ctx.heap()).is_some() {
        return wrap_primitive(
            ctx,
            crate::realm_intrinsics::Intrinsic::SymbolPrototype,
            v,
            |obj, heap, value| {
                let sym = value.as_symbol(heap).expect("rooted symbol primitive");
                crate::object::set_symbol_data(obj, heap, sym)
            },
        );
    }
    if v.as_big_int().is_some() {
        return wrap_primitive(
            ctx,
            crate::realm_intrinsics::Intrinsic::BigIntPrototype,
            v,
            |obj, heap, value| {
                let bigint = value.as_big_int().expect("rooted bigint primitive");
                crate::object::set_bigint_data(obj, heap, bigint)
            },
        );
    }
    Ok(v)
}

/// `true` when this constructor call's `new.target` is the active
/// `Object` function itself (per §20.1.1.1 step 1's "active function
/// object" check). The active realm retains the canonical callable,
/// independently of the mutable global Object binding.
fn new_target_is_self(ctx: &mut NativeCtx<'_>) -> bool {
    let Some(new_target) = ctx.new_target().copied() else {
        return false;
    };
    let interp = ctx.interp_mut();
    let Some(self_ctor) = interp
        .realm_intrinsics
        .callable(crate::IntrinsicCallKind::Object)
    else {
        return false;
    };
    new_target == Value::native_function(self_ctor)
}

fn wrap_primitive<F>(
    ctx: &mut NativeCtx<'_>,
    wrapper_name: crate::realm_intrinsics::Intrinsic,
    value: Value,
    apply_data_slot: F,
) -> Result<Value, NativeError>
where
    F: FnOnce(&mut JsObject, &mut otter_gc::GcHeap, Value) -> Result<(), otter_gc::OutOfMemory>,
{
    ctx.scope(|mut scope| {
        let primitive = scope.value(value);
        let prototype = scope
            .context()
            .interp_mut()
            .primitive_wrapper_prototype(wrapper_name);
        let prototype = prototype.map_err(|error| {
            crate::native_function::vm_to_native_error(
                scope.context().interp_mut(),
                error,
                "Object",
            )
        })?;
        let prototype = scope.value(Value::object(prototype));
        let object = scope.bare_object()?;
        scope.set_prototype(object, Some(prototype))?;
        let mut receiver = scope
            .raw(object)
            .as_object()
            .expect("scoped wrapper object");
        let current = scope.raw(primitive);
        apply_data_slot(&mut receiver, scope.context().heap_mut(), current)?;
        Ok(scope.finish(object))
    })
}
