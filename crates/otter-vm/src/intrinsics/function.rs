//! `%Function%` constructor installer.
//!
//! # Contents
//! Routes through `couch!`. The constructor body builds a fresh
//! function via `build_function_constructor_with_roots` and applies
//! the new-target prototype override (§20.2). Prototype methods come
//! from `FUNCTION_PROTOTYPE_METHODS` via the prototype `method_specs`
//! field. `post_install` wires up:
//! - the `[[Call]]` slot on `Function.prototype` so calling
//!   `Function.prototype()` returns `undefined` (§20.2.3),
//! - the §20.2.3 `length = 0` / `name = ""` properties on the
//!   prototype,
//! - the §AddRestrictedFunctionProperties `caller` / `arguments`
//!   accessor pair on the prototype (both routed to
//!   `%ThrowTypeError%`).
//!
//! # Invariants
//! - Bootstrap allocations publish `global`, constructor, and prototype roots;
//!   raw object handles are reloaded after every allocation that may move them.
//! - Sequential prototype writes use the in-place property API so receiver
//!   relocation is reflected before the next write.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-function-objects>

#![forbid(unsafe_code)]

use crate::ValueWindow;
use crate::function_prototype;
use crate::heap_read::RootCurrent as _;
use crate::js_surface::JsSurfaceError;
use crate::object::{self, JsObject, PropertyDescriptor};
use crate::{NativeCtx, NativeError, Value};
use otter_gc::raw::LocalTransfer as _;

otter_macros::couch! {
    name = "Function",
    feature = CORE,
    constructor = (length = 1, call = function_ctor_call),
    prototype = {
        method_specs = [function_prototype::FUNCTION_PROTOTYPE_METHODS],
    },
    post_install = install_function_prototype_callable_and_accessors,
}

/// `Function(...)` / `new Function(...)` — ECMA-262 §20.2.1.1.
pub(crate) fn function_ctor_call(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    dynamic_function_ctor_call(ctx, args, crate::eval_ops::DynamicFunctionKind::Normal)
}

/// `%GeneratorFunction%(...)` — ECMA-262 §27.3.1.1.
pub(crate) fn generator_function_ctor_call(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    dynamic_function_ctor_call(ctx, args, crate::eval_ops::DynamicFunctionKind::Generator)
}

/// `%AsyncFunction%(...)` — ECMA-262 §27.7.1.1.
pub(crate) fn async_function_ctor_call(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    dynamic_function_ctor_call(ctx, args, crate::eval_ops::DynamicFunctionKind::Async)
}

/// `%AsyncGeneratorFunction%(...)` — ECMA-262 §27.4.1.1.
pub(crate) fn async_generator_function_ctor_call(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    dynamic_function_ctor_call(
        ctx,
        args,
        crate::eval_ops::DynamicFunctionKind::AsyncGenerator,
    )
}

/// §20.2.1.1.1 CreateDynamicFunction shared body for the four
/// dynamic-function constructors.
fn dynamic_function_ctor_call(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    kind: crate::eval_ops::DynamicFunctionKind,
) -> Result<Value, NativeError> {
    let Some(context) = ctx.execution_context().cloned() else {
        return Err(NativeError::TypeError {
            name: "Function",
            reason: "missing execution context for Function constructor".to_string(),
        });
    };
    ctx.scope(|mut scope| {
        // §20.2.1.1.1 CreateDynamicFunction parses the source (step 15,
        // throwing SyntaxError on a malformed body) BEFORE the observable
        // GetPrototypeFromConstructor read (step 20). The parsed function
        // stays rooted through `result_handle` across the getter call.
        let result = scope.with_turn_parts(|interp, stack| {
            interp.build_dynamic_function(stack, &context, args, kind)
        });
        let result =
            result.map_err(|error| error.into_native(scope.context().interp_mut(), "Function"))?;
        let result_handle = scope.value(result);
        let new_target_proto =
            crate::bootstrap::native_new_target_prototype(scope.context(), "Function")?;
        if let Some(proto) = new_target_proto {
            let result = scope.raw(result_handle);
            scope.with_turn_parts(|interp, _| {
                if let Some(native) = result.as_native_function() {
                    native.set_prototype_override(interp.gc_heap_mut(), Some(proto));
                    Ok(())
                } else {
                    interp
                        .set_function_prototype_override(result, proto)
                        .map_err(|error| {
                            crate::native_function::vm_to_native_error(interp, error, "Function")
                        })
                }
            })?;
        }
        Ok(scope.finish(result_handle))
    })
}

/// Post-bootstrap fixup for §20.2.3 `%Function.prototype%`:
/// - Pin a `[[Call]]` slot on the prototype that returns `undefined`
///   so `Function.prototype()` is a legal no-op call site.
/// - Replace the `length` / `name` data properties (couch! defaults
///   would inherit from the ctor's `length = 1` / `name = "Function"`,
///   but the spec requires `length = 0` / `name = ""` on the
///   prototype itself).
/// - Install the `caller` and `arguments` accessor pair, both routed
///   to a single `%ThrowTypeError%` callable (§AddRestrictedFunctionProperties).
fn install_function_prototype_callable_and_accessors(
    heap: &mut otter_gc::GcHeap,
    global: JsObject,
    ctor: crate::native_function::NativeFunction,
) -> Result<(), JsSurfaceError> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    scope.local(global, heap);
    scope.local(ctor.handle(), heap);
    let descriptor = ctor.own_property_descriptor(heap, "prototype");
    let prototype = match descriptor.and_then(|d| match d.kind {
        crate::object::DescriptorKind::Data { value } => value.as_object(),
        _ => None,
    }) {
        Some(p) => p,
        None => return Ok(()),
    };

    let receiver = scope.local(prototype, heap);
    let prototype_call =
        crate::native_function::NativeFunction::new_static(heap, "", 0, function_prototype_call)?;
    let mut prototype = receiver.for_store(heap);
    object::set_call_native(&mut prototype, heap, prototype_call);

    let prototype_length = PropertyDescriptor::data(Value::number_i32(0), false, false, true);
    if !object::define_own_property_in_place(&mut prototype, heap, "length", prototype_length)? {
        return Err(JsSurfaceError::DefinePropertyFailed("[[BuiltinProperty]]"));
    };

    let prototype_name_value = Value::string(crate::string::JsString::from_str("", heap)?);
    let mut prototype = receiver.for_store(heap);
    let prototype_name = PropertyDescriptor::data(prototype_name_value, false, false, true);
    if !object::define_own_property_in_place(&mut prototype, heap, "name", prototype_name)? {
        return Err(JsSurfaceError::DefinePropertyFailed("[[BuiltinProperty]]"));
    };

    function_prototype::install_restricted_accessors(heap, &receiver)
}

/// `Function.prototype()` — returns `undefined` per §20.2.3.
fn function_prototype_call(
    _ctx: &mut NativeCtx<'_>,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    Ok(Value::undefined())
}
