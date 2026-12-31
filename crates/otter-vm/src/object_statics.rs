//! Object constructor and prototype entries with typed descriptor dispatch.
//!
//! # Contents
//! - Context-aware Object constructor and prototype native entries.
//! - Object and Reflect share extensibility methods and Proxy invariants.
//! - Integrity levels select ordinary storage or observable internal methods once.
//! - Object.defineProperty and descriptor batches use the active execution context.
//! - Shared fallible builtin-tag classification for string conversion.
//!
//! # Invariants
//! - The installed native entry selects the operation exactly once.
//! - Object.hasOwn and Object.getOwnPropertyDescriptor use one rooted
//!   key conversion and the same [[GetOwnProperty]] as Reflect.
//! - Operations that can invoke JS run on the current turn. A missing
//!   execution context never selects a partial heap-only implementation.
//! - Array integrity combines indexed state with ordinary expando attributes;
//!   the Array remains the extensibility authority.
//! - String conversion uses the shared rooted interpreter driver. Its builtin
//!   tag uses canonical IsArray before the observable symbol getter, preserving
//!   enduring Array prototype identity and revoked-Proxy exceptions.
//! - Object.setPrototypeOf roots both operands through the shared mutation
//!   owner and returns the collector-forwarded target.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-properties-of-the-object-constructor>
//! - <https://tc39.es/ecma262/#sec-topropertydescriptor>
//! - <https://tc39.es/ecma262/#sec-setintegritylevel>

#![forbid(unsafe_code)]

use crate::ValueWindow;

use crate::js_surface::{Attr, MethodSpec, NamespaceSpec};
use crate::native_function::NativeCall;
use crate::object::{
    DescriptorKind, JsObject, PartialPropertyDescriptor, PropertyDescriptor, PropertyLookup,
};
use crate::object_internal_ops::ObjectIntegrityLevel;
use crate::symbol::JsSymbol;
use crate::{NativeCtx, NativeError, Value, VmError};

#[cfg(test)]
mod prototype_tests;

enum PropertyKey {
    String(String),
    Symbol(JsSymbol),
}

/// Static `Object` constructor-shaped surface installed by bootstrap.
pub static OBJECT_SPEC: NamespaceSpec = NamespaceSpec {
    name: "Object",
    methods: OBJECT_STATIC_METHODS,
    accessors: &[],
    constants: &[],
    attrs: Attr::global_binding(),
};

/// §20.1.2 — the JS-visible `Object` constructor static methods.
/// Consumed by the `couch!` install body (via the
/// `static_method_specs` field) and by `OBJECT_SPEC`.
pub static OBJECT_STATIC_METHODS: &[MethodSpec] = &[
    method("is", 2, native_is),
    method("getPrototypeOf", 1, native_get_prototype_of),
    method("setPrototypeOf", 2, native_set_prototype_of),
    method("create", 2, native_create),
    method("defineProperty", 3, native_define_property),
    method("defineProperties", 2, native_define_properties),
    method(
        "getOwnPropertyDescriptor",
        2,
        native_get_own_property_descriptor,
    ),
    method(
        "getOwnPropertyDescriptors",
        1,
        native_get_own_property_descriptors,
    ),
    method("freeze", 1, native_freeze),
    method("isFrozen", 1, native_is_frozen),
    method("seal", 1, native_seal),
    method("isSealed", 1, native_is_sealed),
    method("preventExtensions", 1, native_prevent_extensions),
    method("isExtensible", 1, native_is_extensible),
    method("keys", 1, native_keys),
    method("values", 1, native_values),
    method("entries", 1, native_entries),
    method("assign", 2, native_assign),
    method("fromEntries", 1, native_from_entries),
    method("hasOwn", 2, native_has_own),
    method("getOwnPropertyNames", 1, native_get_own_property_names),
    method("getOwnPropertySymbols", 1, native_get_own_property_symbols),
    method("groupBy", 2, native_group_by),
];

/// Static methods installed on `Object.prototype`.
pub static OBJECT_PROTOTYPE_METHODS: &[MethodSpec] = &[
    method("toString", 0, native_prototype_to_string),
    method("toLocaleString", 0, native_prototype_to_locale_string),
    method("valueOf", 0, native_prototype_value_of),
    method("hasOwnProperty", 1, native_prototype_has_own_property),
    method(
        "propertyIsEnumerable",
        1,
        native_prototype_property_is_enumerable,
    ),
    method("isPrototypeOf", 1, native_prototype_is_prototype_of),
    method("__defineGetter__", 2, native_prototype_define_getter),
    method("__defineSetter__", 2, native_prototype_define_setter),
    method("__lookupGetter__", 1, native_prototype_lookup_getter),
    method("__lookupSetter__", 1, native_prototype_lookup_setter),
];

const fn method(
    name: &'static str,
    length: u8,
    call: for<'rt> fn(&mut NativeCtx<'rt>, ValueWindow<'_>) -> Result<Value, NativeError>,
) -> MethodSpec {
    MethodSpec {
        name,
        length,
        attrs: Attr::builtin_function(),
        call: NativeCall::Static(call),
    }
}

fn with_context(
    ctx: &mut NativeCtx<'_>,
    name: &'static str,
    perform: impl FnOnce(
        &mut crate::Interpreter,
        &crate::ExecutionContext,
        &mut crate::activation_stack::ActivationStack,
    ) -> Result<Value, crate::CommittedValueError>,
) -> Result<Value, NativeError> {
    let context = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    ctx.with_turn_parts(|vm, stack| {
        perform(vm, context, stack).map_err(|err| err.into_native(vm, name))
    })
}

fn native_create(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let context = ctx.context_ref();
    ctx.with_turn_parts(|vm, stack| {
        vm.do_object_create_with_descriptors(context, stack, args)
            .map_err(|err| err.into_native(vm, "create"))
    })
}

fn native_define_property(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    with_context(ctx, "defineProperty", |vm, context, stack| {
        vm.define_property_or_throw(
            stack,
            context,
            args.argument(0),
            args.argument(1),
            args.argument(2),
        )
    })
}

fn native_define_properties(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    with_context(ctx, "defineProperties", |vm, context, stack| {
        vm.do_object_define_properties(context, stack, args)
    })
}

fn native_assign(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    with_context(ctx, "assign", |vm, context, stack| {
        vm.do_object_assign(context, stack, args)
    })
}

fn native_from_entries(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    with_context(ctx, "fromEntries", |vm, context, stack| {
        vm.object_from_entries(context, stack, args.argument(0))
    })
}

fn native_group_by(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    with_context(ctx, "groupBy", |vm, context, stack| {
        vm.do_object_group_by(context, stack, args)
    })
}

/// Static methods reject nullish targets before converting a key.
/// Prototype methods use the opposite order.
fn target(args: ValueWindow<'_>, name: &'static str) -> Result<Value, NativeError> {
    let value = args.argument(0);
    if value.is_nullish() {
        return Err(NativeError::TypeError {
            name,
            reason: format!("Object.{name} called on null or undefined"),
        });
    }
    Ok(value)
}

fn native_get_own_property_descriptor(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let value = target(args, "getOwnPropertyDescriptor")?;
    let context = ctx.context_ref();
    ctx.with_turn_parts(|vm, stack| {
        vm.own_property_descriptor_object(stack, context, value, args.argument(1))
            .map_err(|err| err.into_native(vm, "getOwnPropertyDescriptor"))
    })
}

fn own_descriptor(
    ctx: &mut NativeCtx<'_>,
    name: &'static str,
    value: Value,
    key: Value,
) -> Result<Option<PropertyDescriptor>, NativeError> {
    let context = ctx.context_ref();
    ctx.with_turn_parts(|vm, stack| {
        vm.get_own_property_descriptor_for_value(stack, context, value, key)
            .map_err(|err| err.into_native(vm, name))
    })
}

fn native_has_own(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let value = target(args, "hasOwn")?;
    Ok(Value::boolean(
        own_descriptor(ctx, "hasOwn", value, args.argument(1))?.is_some(),
    ))
}

fn native_get_own_property_descriptors(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let target = target(args, "getOwnPropertyDescriptors")?;
    with_context(ctx, "getOwnPropertyDescriptors", |vm, context, stack| {
        vm.object_descriptors(context, stack, target)
    })
}

fn native_get_own_property_names(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let target = target(args, "getOwnPropertyNames")?;
    with_context(ctx, "getOwnPropertyNames", |vm, context, stack| {
        vm.object_own_keys(context, stack, target, false)
    })
}

fn native_get_own_property_symbols(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let target = target(args, "getOwnPropertySymbols")?;
    with_context(ctx, "getOwnPropertySymbols", |vm, context, stack| {
        vm.object_own_keys(context, stack, target, true)
    })
}

fn native_keys(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let target = target(args, "keys")?;
    if let Some(obj) = target.as_object()
        && let Some(keys) = ctx
            .cx
            .interp
            .shaped_object_keys(obj)
            .map_err(|err| object_native_error(ctx.cx.interp, "keys", err))?
    {
        return Ok(keys);
    }
    with_context(ctx, "keys", |vm, context, stack| {
        vm.object_keys(context, stack, target)
    })
}

fn native_values(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let target = target(args, "values")?;
    with_context(ctx, "values", |vm, context, stack| {
        vm.object_enumerable_values(context, stack, target, false)
    })
}

fn native_entries(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let target = target(args, "entries")?;
    with_context(ctx, "entries", |vm, context, stack| {
        vm.object_enumerable_values(context, stack, target, true)
    })
}

fn native_is_extensible(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let value = args.argument(0);
    if !value.is_object_type() {
        return Ok(Value::FALSE);
    }
    let context = ctx.context_ref();
    ctx.with_turn_parts(|vm, stack| {
        vm.is_extensible_value(stack, context, &value)
            .map(Value::boolean)
            .map_err(|err| err.into_native(vm, "isExtensible"))
    })
}

fn native_prevent_extensions(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let target = args.argument(0);
    if !target.is_object_type() {
        return Ok(target);
    }
    let context = ctx.context_ref();
    ctx.with_turn_parts(|vm, stack| {
        vm.with_handle_scope(|vm, scope| {
            let root = vm.scoped_value(scope, target);
            if !vm.prevent_extensions_value(stack, context, &target)? {
                return Err(crate::CommittedValueError::JavaScript(
                    vm.err_type("Object.preventExtensions failed".into()),
                ));
            }
            Ok(vm.escape_scoped(root))
        })
        .map_err(|err| err.into_native(vm, "preventExtensions"))
    })
}

fn native_freeze(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    integrity(
        ctx,
        args.argument(0),
        ObjectIntegrityLevel::Frozen,
        false,
        "freeze",
    )
}
fn native_is_frozen(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    integrity(
        ctx,
        args.argument(0),
        ObjectIntegrityLevel::Frozen,
        true,
        "isFrozen",
    )
}
fn native_seal(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    integrity(
        ctx,
        args.argument(0),
        ObjectIntegrityLevel::Sealed,
        false,
        "seal",
    )
}
fn native_is_sealed(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    integrity(
        ctx,
        args.argument(0),
        ObjectIntegrityLevel::Sealed,
        true,
        "isSealed",
    )
}

fn integrity(
    ctx: &mut NativeCtx<'_>,
    mut target: Value,
    level: ObjectIntegrityLevel,
    test: bool,
    name: &'static str,
) -> Result<Value, NativeError> {
    let context = ctx.context_ref();
    let frozen = matches!(level, ObjectIntegrityLevel::Frozen);
    if !target.is_object_type() {
        return Ok(if test { Value::boolean(true) } else { target });
    }
    let vm = &mut *ctx.cx.interp;
    if let Some(array) = target.as_array() {
        if test {
            return Ok(Value::boolean(vm.test_array_integrity_level(array, frozen)));
        }
        return vm
            .set_array_integrity_level(array, frozen)
            .map(Value::array)
            .map_err(|err| object_native_error(vm, name, err));
    }
    if test && let Some(native) = target.as_native_function() {
        return Ok(Value::boolean(if frozen {
            native.is_frozen(vm.gc_heap())
        } else {
            native.is_sealed(vm.gc_heap())
        }));
    }
    // Namespace integrity goes through ownKeys and live export descriptors.
    if let Some(obj) = target.as_object()
        && !(crate::object::state(obj, vm.gc_heap()).is_opaque()
            && crate::object::module_namespace_env(obj, vm.gc_heap()).is_some())
    {
        if test {
            return Ok(Value::boolean(if frozen {
                crate::object::is_frozen(obj, vm.gc_heap())
            } else {
                crate::object::is_sealed(obj, vm.gc_heap())
            }));
        }
        return vm
            .with_handle_scope(|vm, scope| {
                let root = vm.scoped_value(scope, target);
                if frozen {
                    vm.freeze_object(obj)?;
                } else {
                    vm.seal_object(obj)?;
                }
                Ok(vm.escape_scoped(root))
            })
            .map_err(|err| object_native_error(vm, name, err));
    }
    ctx.with_turn_parts(|vm, stack| {
        use crate::native_abi::CommittedValueError;
        let context = context.ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        if test {
            return vm
                .test_integrity_level_value(stack, context, &target, level)
                .map(Value::boolean);
        }
        if !vm.set_integrity_level_value(stack, context, &mut target, level)? {
            return Err(CommittedValueError::JavaScript(
                vm.err_type(format!("Object.{} failed", name).into()),
            ));
        }
        Ok(target)
    })
    .map_err(|err| err.into_native(ctx.cx.interp, name))
}

fn object_native_error(
    interp: &crate::Interpreter,
    name: &'static str,
    err: VmError,
) -> NativeError {
    crate::native_function::vm_to_native_error(interp, err, name)
}

/// §20.1.2.13 `Object.is(value1, value2)` — direct §7.2.11 SameValue.
pub(crate) fn native_is(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let a = args.argument(0);
    let b = args.argument(1);
    Ok(Value::boolean(crate::abstract_ops::same_value(
        &a,
        &b,
        ctx.heap(),
    )))
}

/// §20.1.2.12 `Object.getPrototypeOf(O)` — `[[Prototype]]` of `O`
/// after ToObject coercion. Primitive operands resolve to their
/// respective `%X.prototype%` per §7.1.18.
pub(crate) fn native_get_prototype_of(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let target = args.argument(0);
    if target.is_nullish() {
        return Err(NativeError::TypeError {
            name: "Object.getPrototypeOf",
            reason: "Object.getPrototypeOf called on null or undefined".to_string(),
        });
    }
    let exec_ctx = ctx
        .execution_context()
        .cloned()
        .ok_or_else(|| NativeError::TypeError {
            name: "Object.getPrototypeOf",
            reason: "missing execution context".to_string(),
        })?;
    let closure_id = target.as_closure(ctx.heap()).map(|c| c.cached_function_id);
    let primitive_proto_name = if target.is_boolean() {
        Some("Boolean")
    } else if target.is_number() {
        Some("Number")
    } else if target.is_string() {
        Some("String")
    } else if target.is_symbol() {
        Some("Symbol")
    } else if target.is_big_int() {
        Some("BigInt")
    } else {
        None
    };
    if let Some(name) = primitive_proto_name {
        let proto_result = ctx.interp_mut().constructor_prototype_value(name);
        return proto_result
            .map_err(|err| object_native_error(ctx.cx.interp, "Object.getPrototypeOf", err));
    }
    let function_id = target.as_function().or(closure_id);
    if let Some(function_id) = function_id
        && let Some(proto) = ctx
            .interp_mut()
            .function_kind_prototype_for(&exec_ctx, function_id)
    {
        return Ok(Value::object(proto));
    }
    let ordinary_result = ctx.with_turn_parts(|interp, stack| {
        interp.ordinary_get_prototype_value(stack, &exec_ctx, target, 0)
    });
    ordinary_result.map_err(|err| err.into_native(ctx.cx.interp, "Object.getPrototypeOf"))
}

/// §20.1.2.21 `Object.setPrototypeOf(O, proto)` — assigns the
/// `[[Prototype]]` of `O` to `proto` (which must be Object or Null)
/// and returns `O` after ToObject coercion checks.
fn native_set_prototype_of(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let target = args.argument(0);
    let proto = args.argument(1);
    if target.is_nullish() {
        return Err(NativeError::TypeError {
            name: "Object.setPrototypeOf",
            reason: "Object.setPrototypeOf called on null or undefined".to_string(),
        });
    }
    if !proto.is_null() && !proto.is_object_type() {
        return Err(NativeError::TypeError {
            name: "Object.setPrototypeOf",
            reason: "Object.setPrototypeOf prototype must be an Object or null".to_string(),
        });
    }
    if !target.is_object_type() {
        return Ok(target);
    }
    let exec_ctx = ctx
        .execution_context()
        .cloned()
        .ok_or_else(|| NativeError::TypeError {
            name: "Object.setPrototypeOf",
            reason: "missing execution context".to_string(),
        })?;
    ctx.scope(|mut scope| {
        let target = scope.argument(args, 0);
        let proto = scope.argument(args, 1);
        let target_value = scope.raw(target);
        let proto_value = scope.raw(proto);
        let set_result = scope.with_turn_parts(|interp, stack| {
            interp.set_prototype_value_proxy_aware(stack, &exec_ctx, &target_value, &proto_value)
        });
        let ok = set_result.map_err(|error| {
            error.into_native(scope.context().interp_mut(), "Object.setPrototypeOf")
        })?;
        if !ok {
            return Err(NativeError::TypeError {
                name: "Object.setPrototypeOf",
                reason: "Object.setPrototypeOf failed".to_string(),
            });
        }
        Ok(scope.finish(target))
    })
}

pub(crate) fn native_prototype_to_string(
    ctx: &mut NativeCtx<'_>,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let exec_ctx = ctx
        .execution_context()
        .cloned()
        .ok_or_else(|| NativeError::TypeError {
            name: "toString",
            reason: "missing execution context".to_string(),
        })?;
    let receiver = ctx.this_value().get();
    ctx.with_turn_parts(|interp, stack| {
        interp.ordinary_object_to_string(stack, &exec_ctx, receiver)
    })
    .map_err(|error| error.into_native(ctx.cx.interp, "toString"))
}

pub(crate) fn native_prototype_value_of(
    ctx: &mut NativeCtx<'_>,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    object_prototype_to_object(ctx, "valueOf")
}

fn object_prototype_to_object(
    ctx: &mut NativeCtx<'_>,
    method_name: &'static str,
) -> Result<Value, NativeError> {
    let this_value = ctx.this_value().get();
    let (proto_name, setter): (
        &str,
        fn(&mut JsObject, &mut otter_gc::GcHeap, &Value) -> Result<(), otter_gc::OutOfMemory>,
    ) = if this_value.is_nullish() {
        return Err(NativeError::TypeError {
            name: method_name,
            reason: "cannot convert null or undefined to object".to_string(),
        });
    } else if this_value.is_boolean() {
        ("Boolean", set_primitive_wrapper_data)
    } else if this_value.is_number() {
        ("Number", set_primitive_wrapper_data)
    } else if this_value.is_string() {
        ("String", set_primitive_wrapper_data)
    } else if this_value.is_symbol() {
        ("Symbol", set_primitive_wrapper_data)
    } else if this_value.is_big_int() {
        ("BigInt", set_primitive_wrapper_data)
    } else {
        return Ok(this_value);
    };
    ctx.scope(|mut scope| {
        let primitive = scope.value(this_value);
        let proto = scope
            .context()
            .interp_mut()
            .constructor_prototype_value(proto_name);
        let proto = proto
            .map_err(|error| object_native_error(scope.context().interp_mut(), method_name, error))?
            .as_object()
            .or_else(|| scope.context().interp_mut().object_prototype_object_opt());
        let proto = proto.map(|proto| scope.value(Value::object(proto)));
        let wrapper = scope.bare_object()?;
        scope.set_prototype(wrapper, proto)?;
        let mut receiver = scope
            .raw(wrapper)
            .as_object()
            .expect("scoped primitive wrapper");
        let value = scope.raw(primitive);
        setter(&mut receiver, scope.context().heap_mut(), &value)?;
        Ok(scope.finish(wrapper))
    })
}

fn set_primitive_wrapper_data(
    wrapper: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    value: &Value,
) -> Result<(), otter_gc::OutOfMemory> {
    if let Some(b) = value.as_boolean() {
        crate::object::set_boolean_data(wrapper, heap, b)?;
    } else if let Some(n) = value.as_number() {
        crate::object::set_number_data(wrapper, heap, n)?;
    } else if let Some(s) = value.as_string(heap) {
        crate::object::set_string_data(wrapper, heap, s)?;
    } else if let Some(sym) = value.as_symbol(heap) {
        crate::object::set_symbol_data(wrapper, heap, sym)?;
    } else if let Some(bi) = value.as_big_int() {
        crate::object::set_bigint_data(wrapper, heap, bi)?;
    }
    Ok(())
}

/// §20.1.3.5 `Object.prototype.toLocaleString ( [ reserved1 [ , reserved2 ] ] )`.
///
/// 1. Let `O` be the this value.
/// 2. Return `? Invoke(O, "toString")`.
///
/// Routes through the `Invoke` ladder so user-installed
/// `Boolean.prototype.toString` / `Number.prototype.toString` /
/// other receiver-side overrides are observable. Falls back to
/// `Object.prototype.toString` when no execution context is wired
/// (sync-only fast path used by some embedders).
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-object.prototype.tolocalestring>
fn native_prototype_to_locale_string(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let this_value = ctx.this_value().get();
    if let Some(context) = ctx.execution_context().cloned() {
        let callee_result = ctx.with_turn_parts(|interp, stack| {
            interp.get_property(stack, &context, this_value, "toString")
        });
        let callee =
            callee_result.map_err(|err| err.into_native(ctx.cx.interp, "toLocaleString"))?;
        if crate::is_callable_value(&callee) {
            return ctx.call(callee, this_value, ValueWindow::from(&[]));
        }
        // §20.1.3.5 — `toLocaleString` is `Invoke(O, "toString")`; a
        // non-callable `toString` is a TypeError, not a fall-back to the
        // default Object.prototype.toString.
        return Err(NativeError::TypeError {
            name: "toLocaleString",
            reason: "Property 'toString' is not a function".to_string(),
        });
    }
    native_prototype_to_string(ctx, args)
}

pub(crate) fn native_prototype_has_own_property(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let this_value = ctx.this_value().get();
    // A string or symbol key on an object whose own lookup is its named
    // slots runs no user code and needs no caller context.
    if let (Some(obj), Some(key)) = (this_value.as_object(), args.first())
        && (key.is_string() || key.is_symbol())
        && has_ordinary_own_lookup(obj, ctx.heap())
    {
        // Every own string key of an ordinary object is an interned name: a
        // key no name holds is absent, and any other reads the own slots by
        // its atom, as a named load does, without hashing its spelling.
        if let Some(string) = key.as_string(ctx.heap()) {
            let present = match ctx.cx.interp.interned_string_key(string) {
                None => false,
                Some((atom, name)) => !matches!(
                    crate::object::lookup_own_atom(
                        obj,
                        ctx.heap(),
                        crate::property_atom::AtomizedPropertyKey::new(
                            crate::property_atom::PropertyAtom::new(atom),
                            &name,
                        ),
                    )
                    .lookup,
                    PropertyLookup::Absent
                ),
            };
            return Ok(Value::boolean(present));
        }
        let symbol = key.as_symbol(ctx.heap()).expect("string or symbol");
        return Ok(Value::boolean(crate::object::has_own_symbol(
            obj,
            ctx.heap(),
            symbol,
        )));
    }
    // A closure's own keys are its bag's plus the synthesized `prototype`
    // and metadata: any other key needs only the bag, by atom.
    if let (Some(closure), Some(string)) = (
        this_value.as_closure(ctx.heap()),
        args.first().and_then(|key| key.as_string(ctx.heap())),
    ) {
        match ctx.cx.interp.interned_string_key(string) {
            // No bag key and no synthesized name is a never-interned one.
            None => return Ok(Value::FALSE),
            Some((atom, name))
                if &*name != "prototype"
                    && crate::function_metadata::ordinary_function_metadata_key(&name)
                        .is_none() =>
            {
                let heap = ctx.heap();
                let present = closure.own_props(heap).is_some_and(|bag| {
                    !matches!(
                        crate::object::lookup_own_atom(
                            bag,
                            heap,
                            crate::property_atom::AtomizedPropertyKey::new(
                                crate::property_atom::PropertyAtom::new(atom),
                                &name,
                            ),
                        )
                        .lookup,
                        PropertyLookup::Absent
                    )
                });
                return Ok(Value::boolean(present));
            }
            Some(_) => {}
        }
    }
    let desc = own_descriptor(ctx, "hasOwnProperty", this_value, args.argument(0))?;
    Ok(Value::boolean(desc.is_some()))
}

fn native_prototype_property_is_enumerable(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let target = ctx.this_value().get();
    let desc = own_descriptor(ctx, "propertyIsEnumerable", target, args.argument(0))?;
    Ok(Value::boolean(
        desc.as_ref().is_some_and(PropertyDescriptor::enumerable),
    ))
}

fn native_prototype_is_prototype_of(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let this_value = ctx.this_value().get();
    let target = args.argument(0);
    if !target.is_object_type() {
        return Ok(Value::boolean(false));
    }
    if this_value.is_nullish() {
        return Err(NativeError::TypeError {
            name: "isPrototypeOf",
            reason: "cannot convert null or undefined to object".to_string(),
        });
    }
    if !this_value.is_object_type() {
        return Ok(Value::boolean(false));
    }
    let exec_ctx = ctx
        .execution_context()
        .cloned()
        .ok_or_else(|| NativeError::TypeError {
            name: "isPrototypeOf",
            reason: "missing execution context".to_string(),
        })?;
    let mut current = target;
    for _ in 0..crate::object::PROTO_CHAIN_HARD_CAP {
        let proto_result = ctx.with_turn_parts(|interp, stack| {
            interp.ordinary_get_prototype_value(stack, &exec_ctx, current, 0)
        });
        let proto = proto_result.map_err(|err| err.into_native(ctx.cx.interp, "isPrototypeOf"))?;
        if proto.is_null() {
            return Ok(Value::boolean(false));
        }
        if crate::abstract_ops::same_value(&this_value, &proto, ctx.heap()) {
            return Ok(Value::boolean(true));
        }
        current = proto;
    }
    Ok(Value::boolean(false))
}

/// §B.2.2.1.1 `get Object.prototype.__proto__` — returns the
/// receiver's `[[Prototype]]`.
///
/// 1. Let `O` be `? ToObject(this value)`.
/// 2. Return `? O.[[GetPrototypeOf]]()`.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-get-object.prototype.__proto__>
pub fn native_prototype_proto_get(
    ctx: &mut NativeCtx<'_>,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let this_value = ctx.this_value().get();
    if this_value.is_nullish() {
        return Err(NativeError::TypeError {
            name: "get __proto__",
            reason: "cannot convert null or undefined to object".to_string(),
        });
    }
    // §B.2.2.1.1 step 2 — `Return ? O.[[GetPrototypeOf]]()`. Proxy
    // and other exotic receivers must dispatch through their
    // `[[GetPrototypeOf]]` so user `getPrototypeOf` traps fire
    // observably.
    if let Some(exec_ctx) = ctx.execution_context().cloned() {
        let proto_result = ctx.with_turn_parts(|interp, stack| {
            interp.ordinary_get_prototype_value(stack, &exec_ctx, this_value, 0)
        });
        let result = proto_result.map_err(|err| err.into_native(ctx.cx.interp, "get __proto__"))?;
        return Ok(result);
    }
    // Context-less fallback (sync embedders without a JS frame).
    if let Some(o) = this_value.as_object() {
        return Ok(crate::object::prototype_value(o, ctx.heap()).unwrap_or(Value::null()));
    }
    let recv = ctx.this_value().get();
    let name = if recv.is_boolean() {
        "Boolean"
    } else if recv.is_number() {
        "Number"
    } else if recv.is_string() {
        "String"
    } else if recv.is_symbol() {
        "Symbol"
    } else if recv.is_big_int() {
        "BigInt"
    } else {
        return Ok(Value::null());
    };
    Ok(ctx
        .cx
        .interp
        .constructor_prototype_value(name)
        .unwrap_or(Value::null()))
}

/// §B.2.2.1.2 `set Object.prototype.__proto__` — installs a new
/// `[[Prototype]]`.
///
/// 1. Let `O` be `? RequireObjectCoercible(this value)`.
/// 2. If `Type(proto)` is neither Object nor Null, return undefined.
/// 3. If `Type(O)` is not Object, return undefined.
/// 4. Let `status` be `? O.[[SetPrototypeOf]](proto)`.
/// 5. If `status` is false, throw a TypeError.
/// 6. Return undefined.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-set-object.prototype.__proto__>
pub fn native_prototype_proto_set(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let this_value = ctx.this_value().get();
    if this_value.is_nullish() {
        return Err(NativeError::TypeError {
            name: "set __proto__",
            reason: "cannot convert null or undefined to object".to_string(),
        });
    }
    let proto_value = args.argument(0);
    // §B.2.2.1.2 step 2 — only Object / Null proto values are
    // honoured; everything else returns undefined without mutating.
    // "Object" is the whole lattice: proxies and the exotics whose
    // payloads are not `ObjectBody`-backed are objects too.
    if !(proto_value.is_object_type() || proto_value.is_null()) {
        return Ok(Value::undefined());
    }
    // §B.2.2.1.2 step 3 — non-object receivers silently no-op.
    if !this_value.is_object_type() {
        return Ok(Value::undefined());
    }
    // §20.1.3 — `Object.prototype` is an immutable-prototype
    // exotic. Reject any change that would diverge from its
    // current `[[Prototype]]` so
    // `Object.prototype.__proto__ = X` throws TypeError unless
    // `X` already matches.
    if let Some(obj) = this_value.as_object() {
        let object_proto = ctx.cx.interp.object_prototype_object_opt();
        if object_proto == Some(obj) {
            let current = crate::object::prototype_value(obj, ctx.heap()).unwrap_or(Value::null());
            if !crate::abstract_ops::same_value(&proto_value, &current, ctx.heap()) {
                return Err(NativeError::TypeError {
                    name: "set __proto__",
                    reason: "Immutable prototype object cannot have its prototype changed"
                        .to_string(),
                });
            }
            return Ok(Value::undefined());
        }
    }
    let exec_ctx = ctx
        .execution_context()
        .cloned()
        .ok_or_else(|| NativeError::TypeError {
            name: "set __proto__",
            reason: "missing execution context".to_string(),
        })?;
    let set_result = ctx.with_turn_parts(|interp, stack| {
        interp.set_prototype_value_proxy_aware(stack, &exec_ctx, &this_value, &proto_value)
    });
    let ok = set_result.map_err(|err| err.into_native(ctx.cx.interp, "set __proto__"))?;
    if !ok {
        return Err(NativeError::TypeError {
            name: "set __proto__",
            reason: "cyclic or non-extensible prototype chain".to_string(),
        });
    }
    Ok(Value::undefined())
}

/// §B.2.2.2 `Object.prototype.__defineGetter__(P, getter)`.
///
/// 1. Let `O` be `? ToObject(this value)`.
/// 2. If `IsCallable(getter)` is false, throw a TypeError.
/// 3. Let `desc` be `PropertyDescriptor { [[Get]]: getter, [[Enumerable]]: true,
///    [[Configurable]]: true }`.
/// 4. Let `key` be `? ToPropertyKey(P)`.
/// 5. Perform `? DefinePropertyOrThrow(O, key, desc)`.
/// 6. Return undefined.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-object.prototype.__defineGetter__>
fn native_prototype_define_getter(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    define_accessor_helper(ctx, args, /* is_setter */ false, "__defineGetter__")
}

/// §B.2.2.3 `Object.prototype.__defineSetter__(P, setter)`.
///
/// Mirror of [`native_prototype_define_getter`] for `[[Set]]`.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-object.prototype.__defineSetter__>
fn native_prototype_define_setter(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    define_accessor_helper(ctx, args, /* is_setter */ true, "__defineSetter__")
}

fn define_accessor_helper(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    is_setter: bool,
    method_name: &'static str,
) -> Result<Value, NativeError> {
    let this_value = ctx.this_value().get();
    if this_value.is_nullish() {
        return Err(NativeError::TypeError {
            name: method_name,
            reason: "cannot convert null or undefined to object".to_string(),
        });
    }
    let callable = args.argument(1);
    if !crate::abstract_ops::is_callable_in_heap(&callable, ctx.heap()) {
        return Err(NativeError::TypeError {
            name: method_name,
            reason: "argument is not a function".to_string(),
        });
    }
    let key = native_to_property_key(ctx, args.first().as_ref(), method_name)?;
    let desc = if is_setter {
        PartialPropertyDescriptor {
            set: Some(callable),
            enumerable: Some(true),
            configurable: Some(true),
            ..Default::default()
        }
    } else {
        PartialPropertyDescriptor {
            get: Some(callable),
            enumerable: Some(true),
            configurable: Some(true),
            ..Default::default()
        }
    };
    if let Some(exec_ctx) = ctx.execution_context().cloned()
        && this_value.is_object_type()
    {
        let key = property_key_to_vm_key(&key);
        let define_result = ctx.with_turn_parts(|interp, stack| {
            interp.define_own_property_value(stack, &exec_ctx, &this_value, &key, desc)
        });
        let ok = define_result.map_err(|err| err.into_native(ctx.cx.interp, method_name))?;
        if !ok {
            return Err(NativeError::TypeError {
                name: method_name,
                reason: "cannot redefine property".to_string(),
            });
        }
        return Ok(Value::undefined());
    }

    let Some(mut target) = this_value.as_object() else {
        // §7.1.18 ToObject — primitives wrap. The accessor lands on
        // the transient wrapper which is discarded once the call
        // returns.
        return Ok(Value::undefined());
    };
    let ok = match key {
        PropertyKey::String(name) => {
            crate::object::define_own_property_partial(&mut target, ctx.heap_mut(), &name, desc)?
        }
        PropertyKey::Symbol(sym) => crate::object::define_own_symbol_property_partial(
            &mut target,
            ctx.heap_mut(),
            sym,
            desc,
        )?,
    };
    if !ok {
        return Err(NativeError::TypeError {
            name: method_name,
            reason: "cannot redefine property".to_string(),
        });
    }
    Ok(Value::undefined())
}

/// §B.2.2.4 `Object.prototype.__lookupGetter__(P)`.
///
/// 1. Let `O` be `? ToObject(this value)`.
/// 2. Let `key` be `? ToPropertyKey(P)`.
/// 3. Repeat:
///    a. Let `desc` be `? O.[[GetOwnProperty]](key)`.
///    b. If `desc` is not undefined, return the getter for an accessor
///    descriptor and otherwise return undefined.
///    c. Let `O` be `? O.[[GetPrototypeOf]]()`.
///    d. If `O` is null, return undefined.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-object.prototype.__lookupGetter__>
fn native_prototype_lookup_getter(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    lookup_accessor_helper(
        ctx,
        args,
        /* lookup_setter */ false,
        "__lookupGetter__",
    )
}

/// §B.2.2.5 `Object.prototype.__lookupSetter__(P)`. Mirror for `[[Set]]`.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-object.prototype.__lookupSetter__>
fn native_prototype_lookup_setter(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    lookup_accessor_helper(ctx, args, /* lookup_setter */ true, "__lookupSetter__")
}

fn lookup_accessor_helper(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    lookup_setter: bool,
    method_name: &'static str,
) -> Result<Value, NativeError> {
    let this_value = ctx.this_value().get();
    if this_value.is_nullish() {
        return Err(NativeError::TypeError {
            name: method_name,
            reason: "cannot convert null or undefined to object".to_string(),
        });
    }
    let key = native_to_property_key(ctx, args.first().as_ref(), method_name)?;
    if let Some(exec_ctx) = ctx.execution_context().cloned() {
        let key = property_key_to_vm_key(&key);
        let mut current = match this_value {
            value if value.is_object_type() => Some(value),
            _ => return Ok(Value::undefined()),
        };
        while let Some(value) = current {
            let desc_result = ctx.with_turn_parts(|interp, stack| {
                interp.ordinary_get_own_property_descriptor_value(
                    stack,
                    Some(&exec_ctx),
                    value,
                    &key,
                    0,
                )
            });
            let desc = desc_result.map_err(|err| err.into_native(ctx.cx.interp, method_name))?;
            if let Some(desc) = desc {
                return Ok(match desc.kind {
                    DescriptorKind::Accessor { getter, setter } => {
                        if lookup_setter {
                            setter.unwrap_or(Value::undefined())
                        } else {
                            getter.unwrap_or(Value::undefined())
                        }
                    }
                    DescriptorKind::Data { .. } => Value::undefined(),
                });
            }
            let proto_result = ctx.with_turn_parts(|interp, stack| {
                interp.ordinary_get_prototype_value(stack, &exec_ctx, value, 0)
            });
            let proto = proto_result.map_err(|err| err.into_native(ctx.cx.interp, method_name))?;
            current = if proto.is_null() { None } else { Some(proto) };
        }
        return Ok(Value::undefined());
    }

    let Some(start) = this_value.as_object() else {
        return Ok(Value::undefined());
    };
    let mut current = Some(start);
    while let Some(obj) = current {
        let lookup = match &key {
            PropertyKey::String(name) => crate::object::lookup_own(obj, ctx.heap(), name),
            PropertyKey::Symbol(sym) => crate::object::lookup_own_symbol(obj, ctx.heap(), *sym),
        };
        match lookup {
            PropertyLookup::Accessor { getter, setter, .. } => {
                let value = if lookup_setter { setter } else { getter };
                return Ok(value.unwrap_or(Value::undefined()));
            }
            PropertyLookup::Data { .. } => return Ok(Value::undefined()),
            PropertyLookup::Absent => {
                current = crate::object::prototype(obj, ctx.heap());
            }
        }
    }
    Ok(Value::undefined())
}

fn property_key_to_vm_key(key: &PropertyKey) -> crate::VmPropertyKey<'static> {
    match key {
        PropertyKey::String(name) => crate::VmPropertyKey::OwnedString(name.clone()),
        PropertyKey::Symbol(sym) => crate::VmPropertyKey::Symbol(*sym),
    }
}

fn expect_property_key(
    arg: Option<&Value>,
    heap: &otter_gc::GcHeap,
) -> Result<PropertyKey, VmError> {
    let Some(v) = arg else {
        return Ok(PropertyKey::String("undefined".to_string()));
    };
    if let Some(s) = v.as_string(heap) {
        Ok(PropertyKey::String(s.to_key_spelling(heap)))
    } else if let Some(n) = v.as_number() {
        Ok(PropertyKey::String(n.to_display_string()))
    } else if let Some(b) = v.as_boolean() {
        Ok(PropertyKey::String(
            (if b { "true" } else { "false" }).to_string(),
        ))
    } else if v.is_null() {
        Ok(PropertyKey::String("null".to_string()))
    } else if v.is_undefined() {
        Ok(PropertyKey::String("undefined".to_string()))
    } else if let Some(sym) = v.as_symbol(heap) {
        Ok(PropertyKey::Symbol(sym))
    } else {
        Err(VmError::TypeMismatch)
    }
}

fn native_to_property_key(
    ctx: &mut NativeCtx<'_>,
    arg: Option<&Value>,
    method_name: &'static str,
) -> Result<PropertyKey, NativeError> {
    let value = arg.cloned().unwrap_or(Value::undefined());
    let Some(exec_ctx) = ctx.execution_context().cloned() else {
        let expect_result = expect_property_key(Some(&value), ctx.heap());
        return expect_result.map_err(|err| object_native_error(ctx.cx.interp, method_name, err));
    };
    let key_result =
        ctx.with_turn_parts(|interp, stack| interp.to_property_key_sync(stack, &exec_ctx, value));
    let key = key_result.map_err(|err| err.into_native(ctx.cx.interp, method_name))?;
    match key {
        crate::VmPropertyKey::Symbol(sym) => Ok(PropertyKey::Symbol(sym)),
        crate::VmPropertyKey::Atom(atom) => Ok(PropertyKey::String(atom.name().to_string())),
        crate::VmPropertyKey::String(s) => Ok(PropertyKey::String(s.to_string())),
        crate::VmPropertyKey::OwnedString(s) => Ok(PropertyKey::String(s)),
    }
}

/// Whether `target`'s own properties are exactly its named slots: no string
/// wrapper indices, mapped arguments, host lookup or module namespace.
pub(crate) fn has_ordinary_own_lookup(target: JsObject, gc_heap: &otter_gc::GcHeap) -> bool {
    use crate::object::ShapeState;
    let exotic = ShapeState::STRING_WRAPPER_MASK
        | ShapeState::MAPPED_ARGUMENTS_MASK
        | ShapeState::HOST_LOOKUP_MASK;
    // Both namespace kinds are born with the host lookup fact.
    crate::object::state(target, gc_heap).bits() & exotic == 0
}
