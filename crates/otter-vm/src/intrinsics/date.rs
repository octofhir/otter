//! Native Date constructor and static methods.
//!
//! # Contents
//! - Date(), new Date(), Date.now, Date.parse and Date.UTC.
//! - Shared conversion of calendar components in source order.
//!
//! # Invariants
//! - The VM constructs the ordinary receiver before the native entry.
//! - Only supplied components up to milliseconds are coerced. Each read
//!   comes from the live call window after earlier conversions complete.
//! - A Date object contributes its internal time without guest conversion.
//!
//! # See also
//! - [crate::date] owns parsing, time arithmetic and host-zone resolution.

#![forbid(unsafe_code)]

use crate::abstract_ops::ToPrimitiveHint;
use crate::{JsString, NativeCtx, NativeError, Value, ValueWindow, date};

fn date_now_call(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    Ok(Value::number_f64(ctx.interp_mut().local_time_zone.now_ms()))
}

fn date_parse_call(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let context = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    ctx.with_turn_parts(|vm, stack| {
        let text = vm
            .coerce_to_string(stack, context, &args.argument(0))
            .map_err(|error| error.into_native(vm, "Date.parse"))?;
        Ok(Value::number_f64(date::parse_date(
            &mut vm.local_time_zone,
            &text,
        )))
    })
}

fn date_utc_call(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let [year, month, day, hour, min, sec, ms] = components(ctx, args, "Date.UTC")?;
    Ok(Value::number_f64(date::make_date(
        year, month, day, hour, min, sec, ms,
    )))
}

fn date_ctor_call(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    if !ctx.is_construct_call() {
        let zone = &mut ctx.interp_mut().local_time_zone;
        let now = zone.now_ms();
        let text = date::prototype::local_date_time_string(zone, now)
            .unwrap_or_else(|| "Invalid Date".to_string());
        return Ok(Value::string(JsString::from_str(&text, ctx.heap_mut())?));
    }
    let time = match args.len() {
        0 => ctx.interp_mut().local_time_zone.now_ms(),
        1 => single_date_value(ctx, args.at(0))?,
        _ => {
            let [year, month, day, hour, min, sec, ms] = components(ctx, args, "Date")?;
            date::make_local_date(
                &mut ctx.interp_mut().local_time_zone,
                year,
                month,
                day,
                hour,
                min,
                sec,
                ms,
            )
        }
    };
    let mut receiver = ctx
        .this_value()
        .get()
        .as_object()
        .ok_or(NativeError::InvalidOperand)?;
    crate::object::set_date_data(&mut receiver, ctx.heap_mut(), time);
    Ok(Value::object(receiver))
}

fn single_date_value(ctx: &mut NativeCtx<'_>, value: Value) -> Result<f64, NativeError> {
    if let Some(obj) = value.as_object()
        && let Some(time) = crate::object::date_data(obj, ctx.heap())
    {
        return Ok(time);
    }
    let context = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    ctx.with_turn_parts(|vm, stack| {
        let primitive = vm
            .evaluate_to_primitive(stack, context, &value, ToPrimitiveHint::Default)
            .map_err(|error| error.into_native(vm, "Date"))?;
        if let Some(text) = primitive.as_string(vm.gc_heap()) {
            let text = text.to_lossy_string(vm.gc_heap());
            return Ok(date::parse_date(&mut vm.local_time_zone, &text));
        }
        crate::coerce::primitive_to_number(vm, &primitive)
            .map(|n| n.as_f64())
            .map_err(|error| crate::native_function::vm_to_native_error(vm, error, "Date"))
    })
}

/// UTC accepts a missing month. Explicit undefined still converts to NaN.
fn components(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    name: &'static str,
) -> Result<[f64; 7], NativeError> {
    let context = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    ctx.with_turn_parts(|vm, stack| {
        let mut parts = [f64::NAN, 0., 1., 0., 0., 0., 0.];
        for (part, arg) in parts.iter_mut().zip(args.iter()) {
            *part = vm
                .coerce_to_number(stack, context, &arg)
                .map_err(|error| error.into_native(vm, name))?
                .as_f64();
        }
        let year = parts[0].trunc();
        if (0.0..=99.0).contains(&year) {
            parts[0] = year + 1900.0;
        }
        Ok(parts)
    })
}

otter_macros::couch! {
    name = "Date",
    feature = CORE,
    constructor = (length = 7, call = date_ctor_call, ordinary_receiver = true),
    statics = {
        "now"   / 0 => date_now_call,
        "parse" / 1 => date_parse_call,
        "UTC"   / 7 => date_utc_call,
    },
    prototype = {
        method_specs = [
            crate::date::prototype::DATE_PROTOTYPE_METHODS,
            crate::date::prototype::DATE_PROTOTYPE_EXTRA_METHODS,
        ],
    },
}
