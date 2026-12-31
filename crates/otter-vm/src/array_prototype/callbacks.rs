//! Callback iteration for Array and TypedArray prototype methods.
//!
//! # Contents
//! - Static method entries select the receiver contract and callback operation.
//! - One walk owns callback arguments, reduction, early exits and work charges.
//! - Ordinary properties and integer-indexed views retain their own access rules.
//!
//! # Invariants
//! Capture the length once. Read each element at the time it is visited.
//! FindViaPredicate uses Get alone. Other ordinary methods skip absent properties.
//! Species construction precedes map and ordinary filter. Typed filter constructs
//! after selection. Every value reused after a guest effect has a scoped home.
//!
//! # See also
//! [super::flatten] implements flatMap. [crate::binary::typed_array_prototype]
//! owns view construction. [crate::binary::dispatch] converts stored values.
#![forbid(unsafe_code)]

use super::indexed::Family;
use crate::{
    NativeCtx, NativeError, Value, ValueWindow,
    binary::dispatch::store_element,
    native_abi::CommittedValueError::{self, Fatal, JavaScript},
};

// Each native identity has one fixed receiver contract. A borrowed Array
// method on a typed view must still run the ordinary property algorithm.
macro_rules! callbacks {
    ($($kind:ident => $array:ident $(, $typed:ident)?;)*) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Method { $($kind,)* }
        $(
            pub(super) fn $array(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
                invoke(ctx, args, Family::Ordinary, Method::$kind)
            }
            $(
                pub(crate) fn $typed(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
                    invoke(ctx, args, Family::Typed, Method::$kind)
                }
            )?
        )*
    };
}

callbacks! {
    ForEach => native_for_each, ta_for_each;
    Map => native_map, ta_map;
    Filter => native_filter, ta_filter;
    Some => native_some, ta_some;
    Every => native_every, ta_every;
    Find => native_find, ta_find;
    FindIndex => native_find_index, ta_find_index;
    FindLast => native_find_last, ta_find_last;
    FindLastIndex => native_find_last_index, ta_find_last_index;
    Reduce => native_reduce, ta_reduce;
    ReduceRight => native_reduce_right, ta_reduce_right;
    FlatMap => native_flat_map;
}

fn invoke(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    family: Family,
    method: Method,
) -> Result<Value, NativeError> {
    let name = match family {
        Family::Ordinary => "Array.prototype callback",
        Family::Typed => "TypedArray.prototype callback",
    };
    let receiver = ctx.this_value().get();
    let context = ctx
        .execution_context()
        .ok_or_else(|| NativeError::TypeError {
            name,
            reason: "missing execution context".into(),
        })?;
    ctx.with_turn_parts(|vm, stack| {
        vm.with_handle_scope(|vm, scope| {
            let receiver = match family {
                Family::Ordinary if receiver.is_nullish() => {
                    return Err(JavaScript(vm.err_type(
                        "Array.prototype method called on null or undefined".into(),
                    )));
                }
                Family::Ordinary if !receiver.is_object_type() => {
                    vm.box_primitive(receiver).map_err(JavaScript)?
                }
                _ => receiver,
            };
            let source = vm.scoped_value(scope, receiver);
            // The native window is traced, including through boxing and length getters.
            let len = family.length(vm, stack, context, receiver)?;
            let callback = args.argument(0);
            if !vm.is_callable_runtime(&callback) {
                return Err(JavaScript(vm.err_type("callback is not a function".into())));
            }
            let callback = vm.scoped_value(scope, callback);
            let second = vm.scoped_value(scope, args.argument(1));
            let mut output = None;
            if method == Method::Map
                || (family == Family::Ordinary
                    && matches!(method, Method::Filter | Method::FlatMap))
            {
                let length = if method == Method::Map { len } else { 0 };
                let target = match family {
                    Family::Ordinary => {
                        vm.array_species_create(stack, context, vm.escape_scoped(source), length)?
                    }
                    Family::Typed => {
                        vm.typed_array_species_create(stack, context, source, length)?
                    }
                };
                let target = vm.scoped_value(scope, target);
                if method == Method::FlatMap {
                    vm.flatten_into_array(
                        stack,
                        context,
                        vm.escape_scoped(target),
                        vm.escape_scoped(source),
                        len,
                        0,
                        1,
                        Some((vm.escape_scoped(callback), vm.escape_scoped(second))),
                    )?;
                    return Ok(vm.escape_scoped(target));
                }
                output = Some(target);
            }

            let reverse = matches!(
                method,
                Method::FindLast | Method::FindLastIndex | Method::ReduceRight
            );
            let visit_absent = family == Family::Typed
                || matches!(
                    method,
                    Method::Find | Method::FindIndex | Method::FindLast | Method::FindLastIndex
                );
            let reduce = matches!(method, Method::Reduce | Method::ReduceRight);
            let mut seeded = args.len() >= 2;
            // The second argument is either thisArg or the running accumulator.
            let element = vm.scoped_value(scope, Value::UNDEFINED);
            let mut kept = Vec::new();
            let mut next = 0;
            for offset in 0..len {
                vm.charge_native_loop_iteration().map_err(Fatal)?;
                let index = if reverse { len - 1 - offset } else { offset };
                let Some(value) =
                    family.element(vm, stack, context, source, index, visit_absent)?
                else {
                    continue;
                };
                if reduce && !seeded {
                    vm.set_scoped(second, value);
                    seeded = true;
                    continue;
                }
                vm.set_scoped(element, value);
                let receiver = vm.escape_scoped(source);
                let key = Value::number_f64(index as f64);
                let second_value = vm.escape_scoped(second);
                let (this_arg, actuals) = if reduce {
                    (
                        Value::UNDEFINED,
                        smallvec::smallvec![second_value, value, key, receiver],
                    )
                } else {
                    (second_value, smallvec::smallvec![value, key, receiver])
                };
                let result = vm
                    .run_callable_sync_rooted(
                        stack,
                        Some(context),
                        &vm.escape_scoped(callback),
                        this_arg,
                        actuals,
                    )
                    .map_err(CommittedValueError::completed_call)?;
                match method {
                    Method::ForEach => {}
                    Method::Reduce | Method::ReduceRight => vm.set_scoped(second, result),
                    Method::Map => {
                        let target = output.expect("map species");
                        match family {
                            Family::Ordinary => vm.create_data_property_array_index(
                                stack,
                                context,
                                vm.escape_scoped(target),
                                index,
                                result,
                            )?,
                            Family::Typed => {
                                store_element(vm, stack, context, target, index, result)?
                            }
                        }
                    }
                    Method::Filter if result.to_boolean(&vm.gc_heap) => {
                        let selected = vm.escape_scoped(element);
                        if let Some(target) = output {
                            vm.create_data_property_array_index(
                                stack,
                                context,
                                vm.escape_scoped(target),
                                next,
                                selected,
                            )?;
                            next += 1;
                        } else {
                            kept.push(vm.scoped_value(scope, selected));
                        }
                    }
                    Method::Find | Method::FindLast if result.to_boolean(&vm.gc_heap) => {
                        return Ok(vm.escape_scoped(element));
                    }
                    Method::FindIndex | Method::FindLastIndex if result.to_boolean(&vm.gc_heap) => {
                        return Ok(key);
                    }
                    Method::Some if result.to_boolean(&vm.gc_heap) => {
                        return Ok(Value::boolean(true));
                    }
                    Method::Every if !result.to_boolean(&vm.gc_heap) => {
                        return Ok(Value::boolean(false));
                    }
                    _ => {}
                }
            }
            match method {
                Method::Filter if family == Family::Typed => {
                    let target =
                        vm.typed_array_species_create(stack, context, source, kept.len())?;
                    let target = vm.scoped_value(scope, target);
                    for (index, item) in kept.into_iter().enumerate() {
                        store_element(vm, stack, context, target, index, vm.escape_scoped(item))?;
                    }
                    Ok(vm.escape_scoped(target))
                }
                Method::Map | Method::Filter => {
                    Ok(vm.escape_scoped(output.expect("species result")))
                }
                Method::Reduce | Method::ReduceRight if seeded => Ok(vm.escape_scoped(second)),
                Method::Reduce | Method::ReduceRight => Err(JavaScript(
                    vm.err_type("empty array with no initial value".into()),
                )),
                Method::Some | Method::Every => Ok(Value::boolean(method == Method::Every)),
                Method::FindIndex | Method::FindLastIndex => Ok(Value::number_i32(-1)),
                Method::ForEach | Method::Find | Method::FindLast => Ok(Value::UNDEFINED),
                Method::FlatMap => unreachable!("flatten owns flatMap"),
            }
        })
        .map_err(|error| error.into_native(vm, name))
    })
}
