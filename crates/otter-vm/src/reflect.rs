//! ECMAScript Reflect namespace.
//!
//! # Contents
//! - Direct native entries for the namespace's own properties.
//! - [keyed] checks the target before converting a property key.
//! - Reflect.apply is a VM intrinsic and shares argument forwarding with apply.
//!
//! # Invariants
//! - The namespace specification owns names and arities. Internal methods
//!   own the actual object and proxy operations.
//! - Key coercion and argument-list access can run guest code. Targets remain
//!   in traced slots and any later arguments are read from the live window.
//! - A rejected definition or assignment returns false. Abrupt completions
//!   reach the native error boundary once.
//!
//! # See also
//! - [crate::object_internal_ops] and [crate::function_ops].

#![forbid(unsafe_code)]

use crate::native_abi::CommittedValueError;
use crate::{
    ActivationStack, ExecutionContext, Interpreter, NativeCtx, NativeError, Value, ValueWindow,
    VmError, VmPropertyKey,
};

otter_macros::holt! {
    name = "Reflect",
    feature = CORE,
    link_object_prototype = true,
    methods = {
        "apply"                    / 3 => intrinsic ReflectApply,
        "construct"                / 2 => native_construct,
        "defineProperty"           / 3 => native_define_property,
        "deleteProperty"           / 2 => native_delete_property,
        "get"                      / 2 => native_get,
        "getOwnPropertyDescriptor" / 2 => native_get_own_property_descriptor,
        "getPrototypeOf"           / 1 => native_get_prototype_of,
        "has"                      / 2 => native_has,
        "isExtensible"             / 1 => native_is_extensible,
        "ownKeys"                  / 1 => native_own_keys,
        "preventExtensions"        / 1 => native_prevent_extensions,
        "set"                      / 3 => native_set,
        "setPrototypeOf"           / 2 => native_set_prototype_of,
    },
}

/// Borrow the current source and preserve the original exception disposition.
fn reflect(
    ctx: &mut NativeCtx<'_>,
    operation: impl FnOnce(
        &mut Interpreter,
        &mut ActivationStack,
        &ExecutionContext,
    ) -> Result<Value, CommittedValueError>,
) -> Result<Value, NativeError> {
    let context = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    ctx.with_turn_parts(|vm, stack| operation(vm, stack, context))
        .map_err(|error| error.into_native(ctx.interp_mut(), "Reflect"))
}

fn target(args: ValueWindow<'_>) -> Result<Value, CommittedValueError> {
    args.first()
        .filter(|value| value.is_object_type())
        .ok_or(CommittedValueError::JavaScript(VmError::TypeMismatch))
}

fn keyed(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    operation: impl FnOnce(
        &mut Interpreter,
        &mut ActivationStack,
        &ExecutionContext,
        Value,
        &VmPropertyKey<'_>,
    ) -> Result<Value, CommittedValueError>,
) -> Result<Value, NativeError> {
    reflect(ctx, |vm, stack, context| {
        let object = target(args)?;
        vm.with_handle_scope(|vm, scope| {
            let object = vm.scoped_value(scope, object);
            let mut spelling = Default::default();
            let key =
                vm.scoped_property_key(stack, context, scope, args.argument(1), &mut spelling)?;
            operation(vm, stack, context, vm.escape_scoped(object), &key)
        })
    })
}

fn native_construct(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    reflect(ctx, |vm, stack, context| {
        let target = args.argument(0);
        if !crate::is_constructor_runtime(&target, context, vm.gc_heap())
            || args.get(2).is_some_and(|new_target| {
                !crate::is_constructor_runtime(&new_target, context, vm.gc_heap())
            })
        {
            return Err(CommittedValueError::JavaScript(VmError::NotCallable));
        }
        // The window owns both constructors through length and index getters.
        let arguments = vm.create_list_from_array_like(stack, context, args.argument(1))?;
        let target = args.argument(0);
        let new_target = args.get(2).unwrap_or(target);
        vm.run_construct_sync_rooted(stack, context, &target, new_target, arguments, 0)
            .map_err(CommittedValueError::completed_call)
    })
}

fn native_define_property(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    reflect(ctx, |vm, stack, context| {
        let defined = vm.define_property_from_values(
            stack,
            context,
            args.argument(0),
            args.argument(1),
            args.argument(2),
        )?;
        Ok(Value::boolean(defined.is_some()))
    })
}

fn native_delete_property(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    keyed(ctx, args, |vm, stack, context, object, key| {
        vm.ordinary_delete_value(stack, context, object, key, 0)
            .map(Value::boolean)
    })
}

fn native_get(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    keyed(ctx, args, |vm, stack, context, object, key| {
        vm.get_with_receiver(
            stack,
            Some(context),
            object,
            args.get(2).unwrap_or(object),
            key,
        )
    })
}

fn native_has(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    keyed(ctx, args, |vm, stack, context, object, key| {
        vm.ordinary_has_property_value(stack, Some(context), object, key, 0)
            .map(Value::boolean)
    })
}

fn native_set(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    keyed(ctx, args, |vm, stack, context, object, key| {
        let receiver = args.get(3).unwrap_or(object);
        vm.ordinary_set_data_value(stack, context, object, key, args.argument(2), receiver, 0)
            .map(Value::boolean)
    })
}

fn native_get_own_property_descriptor(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    reflect(ctx, |vm, stack, context| {
        vm.own_property_descriptor_object(stack, Some(context), target(args)?, args.argument(1))
    })
}

fn native_own_keys(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    reflect(ctx, |vm, stack, context| {
        vm.with_handle_scope(|vm, scope| {
            let keys = vm.scoped_own_keys(scope, stack, context, target(args)?)?;
            vm.scoped_array_from(scope, &keys)
                .map(|array| vm.escape_scoped(array))
                .map_err(CommittedValueError::JavaScript)
        })
    })
}

fn native_get_prototype_of(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    reflect(ctx, |vm, stack, context| {
        vm.ordinary_get_prototype_value(stack, context, target(args)?, 0)
    })
}

fn native_set_prototype_of(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    reflect(ctx, |vm, stack, context| {
        let object = target(args)?;
        let proto = args.argument(1);
        if !proto.is_object_type() && !proto.is_null() {
            return Err(CommittedValueError::JavaScript(VmError::TypeMismatch));
        }
        vm.set_prototype_value_proxy_aware(stack, context, &object, &proto)
            .map(Value::boolean)
    })
}

fn native_is_extensible(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    reflect(ctx, |vm, stack, context| {
        vm.is_extensible_value(stack, Some(context), &target(args)?)
            .map(Value::boolean)
    })
}

fn native_prevent_extensions(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    reflect(ctx, |vm, stack, context| {
        vm.prevent_extensions_value(stack, Some(context), &target(args)?)
            .map(Value::boolean)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_context() -> ExecutionContext {
        ExecutionContext::from_module(
            crate::test_support::minimal_bytecode_module("reflect-test.ts"),
            Default::default(),
        )
        .expect("valid bytecode fixture")
    }

    #[test]
    fn get_own_property_descriptor_uses_runtime_rooted_object_allocation() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let mut target =
            crate::object::alloc_object_old_for_fixture(interp.gc_heap_mut()).expect("target");
        assert!(
            crate::object::define_own_property_in_place(
                &mut target,
                interp.gc_heap_mut(),
                "answer",
                crate::object::PropertyDescriptor::data(
                    Value::number(crate::NumberValue::from_i32(42)),
                    true,
                    true,
                    true
                )
            )
            .expect("fixture property allocation")
        );
        let context = empty_context();
        let key =
            Value::string(crate::JsString::from_str("answer", interp.gc_heap_mut()).expect("key"));
        let before = interp.gc_heap().stats().new_allocated_bytes;
        let result = NativeCtx::with_host_context(
            &mut interp,
            crate::NativeCallInfo::default_call(),
            Some(&context),
            |ctx| {
                native_get_own_property_descriptor(
                    ctx,
                    ValueWindow::from(&[Value::object(target), key]),
                )
            },
        )
        .expect("descriptor");

        let after = interp.gc_heap().stats().new_allocated_bytes;
        assert!(
            after > before,
            "Reflect.getOwnPropertyDescriptor should allocate descriptor objects in young space"
        );
        assert!(result.is_object());
    }

    #[test]
    fn own_keys_uses_runtime_rooted_array_allocation() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let mut target =
            crate::object::alloc_object_old_for_fixture(interp.gc_heap_mut()).expect("target");
        assert!(
            crate::object::define_own_property_in_place(
                &mut target,
                interp.gc_heap_mut(),
                "a",
                crate::object::PropertyDescriptor::data(Value::boolean(true), true, true, true)
            )
            .expect("fixture property allocation")
        );
        let context = empty_context();
        let before = interp.gc_heap().stats().new_allocated_bytes;
        let result = NativeCtx::with_host_context(
            &mut interp,
            crate::NativeCallInfo::default_call(),
            Some(&context),
            |ctx| native_own_keys(ctx, ValueWindow::from(&[Value::object(target)])),
        )
        .expect("ownKeys");

        let after = interp.gc_heap().stats().new_allocated_bytes;
        assert!(
            after > before,
            "Reflect.ownKeys should allocate the key array in young space"
        );
        assert!(result.is_array());
    }
}
