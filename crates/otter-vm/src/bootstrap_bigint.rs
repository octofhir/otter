//! BigInt constructor, width conversions and prototype entries.
//!
//! # Contents
//! - BigInt permits integral Number input. The width operations use ToBigInt.
//! - Prototype methods unwrap primitive and boxed receivers.
//!
//! # Invariants
//! - Convert the width before reading the operand from the live argument window.
//! - Only the declared arguments are coerced. Guest exceptions and allocator
//!   failures use the native completion boundary.
//!
//! # See also
//! - [crate::coerce] and [crate::bigint::ops].

#![forbid(unsafe_code)]

use crate::bigint::{BigIntValue, ops};
use crate::{NativeCtx, NativeError, Value, ValueWindow};

otter_macros::couch! {
    name = "BigInt",
    string_tag = "BigInt",
    feature = CORE,
    constructor = (length = 1, call = bigint_ctor_call),
    statics = {
        "asIntN"  / 2 => bigint_static_as_int_n,
        "asUintN" / 2 => bigint_static_as_uint_n,
    },
    prototype = {
        methods = {
            "toString"       / 0 => bigint_proto_to_string,
            "toLocaleString" / 0 => bigint_proto_to_locale_string,
            "valueOf"        / 0 => bigint_proto_value_of,
        },
    },
}

fn bigint_ctor_call(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    const NAME: &str = "BigInt";
    if ctx.is_construct_call() {
        return Err(NativeError::TypeError {
            name: NAME,
            reason: "BigInt is not a constructor".to_owned(),
        });
    }
    let context = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    ctx.with_turn_parts(|vm, stack| {
        let primitive = vm
            .evaluate_to_primitive(
                stack,
                context,
                &args.argument(0),
                crate::abstract_ops::ToPrimitiveHint::Number,
            )
            .map_err(|error| error.into_native(vm, NAME))?;
        if let Some(number) = primitive.as_number() {
            let n = number.as_f64();
            if !n.is_finite() || n.fract() != 0. {
                return Err(NativeError::RangeError {
                    name: NAME,
                    reason: "BigInt requires a finite integer".to_owned(),
                });
            }
            return Ok(Value::big_int(ops::from_f64_integral(vm.gc_heap_mut(), n)?));
        }
        crate::coerce::primitive_to_big_int(vm, primitive)
            .map(Value::big_int)
            .map_err(|error| error.into_native(vm, NAME))
    })
}

fn bigint_static_as_int_n(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    clip(ctx, args, "BigInt.asIntN", ops::as_int_n)
}

fn bigint_static_as_uint_n(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    clip(ctx, args, "BigInt.asUintN", ops::as_uint_n)
}

fn clip(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    name: &'static str,
    operation: fn(&mut otter_gc::GcHeap, u64, BigIntValue) -> Result<BigIntValue, ops::OpError>,
) -> Result<Value, NativeError> {
    let bits = crate::coerce::to_index_or_throw(ctx, args.argument(0), name)?;
    let context = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    ctx.with_turn_parts(|vm, stack| {
        let value = crate::coerce::to_big_int_or_throw(vm, stack, context, &args.argument(1))
            .map_err(|error| error.into_native(vm, name))?;
        operation(vm.gc_heap_mut(), bits as u64, value)
            .map(Value::big_int)
            .map_err(|error| match error {
                ops::OpError::OutOfMemory(oom) => oom.into(),
                other => NativeError::RangeError {
                    name,
                    reason: other.to_string(),
                },
            })
    })
}

fn receiver(ctx: &NativeCtx<'_>, name: &'static str) -> Result<BigIntValue, NativeError> {
    let value = ctx.this_value().get();
    value
        .as_big_int()
        .or_else(|| {
            value
                .as_object()
                .and_then(|obj| crate::object::bigint_data(obj, ctx.heap()))
        })
        .ok_or_else(|| NativeError::TypeError {
            name,
            reason: "this is not a BigInt".to_owned(),
        })
}

fn bigint_proto_to_string(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    const NAME: &str = "BigInt.prototype.toString";
    let input = receiver(ctx, NAME)?;
    ctx.scope(|mut scope| {
        let value = scope.value(Value::big_int(input));
        let radix = args.argument(0);
        let radix = if radix.is_undefined() {
            10
        } else {
            let context = scope
                .context()
                .context_ref()
                .ok_or(NativeError::InvalidOperand)?;
            let n = scope.with_turn_parts(|vm, stack| {
                vm.integer_or_infinity_for_arg(stack, context, Some(&radix))
                    .map_err(|error| error.into_native(vm, NAME))
            })?;
            if !(2.0..=36.0).contains(&n) {
                return Err(NativeError::RangeError {
                    name: NAME,
                    reason: "radix must be an integer in [2, 36]".to_owned(),
                });
            }
            n as u32
        };
        let value = scope
            .raw(value)
            .as_big_int()
            .ok_or(NativeError::InvalidOperand)?;
        let text = value.to_string_radix(scope.context().heap(), radix);
        let result = scope.string(&text)?;
        Ok(scope.finish(result))
    })
}

fn bigint_proto_to_locale_string(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let text = receiver(ctx, "BigInt.prototype.toLocaleString")?.to_decimal_string(ctx.heap());
    crate::intl::number_format::to_locale_string_exact(
        ctx,
        &text,
        args.argument(0),
        args.argument(1),
    )
}

fn bigint_proto_value_of(
    ctx: &mut NativeCtx<'_>,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    receiver(ctx, "BigInt.prototype.valueOf").map(Value::big_int)
}
