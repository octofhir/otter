//! `Temporal.Duration` — calendar / time difference value.
//!
//! # Contents
//! - Construction, arithmetic and formatting backed by [`temporal::Duration`].
//! - Shared property-bag reads for Temporal and Intl duration conversion.
//!
//! # Invariants
//! - Fields are observed in alphabetical order. Each getter and numeric
//!   conversion can collect, so the next read reloads its rooted receiver.
//! - Locale processing uses an owned copy of the validated receiver.
//!
//! # See also
//! - <https://tc39.es/proposal-temporal/#sec-temporal-duration-objects>

#![allow(missing_docs)]

use crate::ValueWindow;
use crate::temporal::helpers::{FieldSet, prepare_fields};
use std::str::FromStr;

use crate::js_surface::{Attr, MethodSpec};
use crate::native_function::NativeCall;
use crate::temporal::helpers::parse_to_string_rounding_options;
use crate::temporal::helpers::{
    arg_or_undef, js_string_value, make_temporal, opt_integer_if_integral, options_object,
    require_construct, require_duration, temporal_err,
};
use crate::temporal::payload::{JsTemporal, TemporalPayload};
use crate::{NativeCtx, NativeError, Value};

const CLASS: &str = "Temporal.Duration";

/// §7.1.1 `Temporal.Duration(years, months, weeks, days, hours,
/// minutes, seconds, milliseconds, microseconds, nanoseconds)`.
pub fn construct(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    require_construct(ctx, CLASS)?;
    let years = opt_integer_if_integral(ctx, args, 0, CLASS, "years")? as i64;
    let months = opt_integer_if_integral(ctx, args, 1, CLASS, "months")? as i64;
    let weeks = opt_integer_if_integral(ctx, args, 2, CLASS, "weeks")? as i64;
    let days = opt_integer_if_integral(ctx, args, 3, CLASS, "days")? as i64;
    let hours = opt_integer_if_integral(ctx, args, 4, CLASS, "hours")? as i64;
    let minutes = opt_integer_if_integral(ctx, args, 5, CLASS, "minutes")? as i64;
    let seconds = opt_integer_if_integral(ctx, args, 6, CLASS, "seconds")? as i64;
    let ms = opt_integer_if_integral(ctx, args, 7, CLASS, "milliseconds")? as i64;
    let us = opt_integer_if_integral(ctx, args, 8, CLASS, "microseconds")? as i128;
    let ns = opt_integer_if_integral(ctx, args, 9, CLASS, "nanoseconds")? as i128;
    let dur = temporal::Duration::new(
        years, months, weeks, days, hours, minutes, seconds, ms, us, ns,
    )
    .map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::Duration(dur))
}

fn from(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let first = arg_or_undef(args, 0);
    let dur = parse_duration_arg(ctx, &first)?;
    make_temporal(ctx, TemporalPayload::Duration(dur))
}

fn compare(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let a = parse_duration_arg(ctx, &arg_or_undef(args, 0))?;
    let b = parse_duration_arg(ctx, &arg_or_undef(args, 1))?;
    // §7.3.34: GetOptionsObject(options) — a non-object, non-undefined
    // options argument is a TypeError before relativeTo is read.
    options_object(&arg_or_undef(args, 2), CLASS)?;
    let relative_to = parse_relative_to(ctx, args, 2)?;
    let n = match a
        .compare(&b, relative_to)
        .map_err(|e| temporal_err(e, CLASS))?
    {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    };
    Ok(Value::number_i32(n))
}

fn parse_duration_arg(
    ctx: &mut NativeCtx<'_>,
    v: &Value,
) -> Result<temporal::Duration, NativeError> {
    if let Some(t) = v.as_temporal(ctx.heap()) {
        match t.payload_clone(ctx.heap()) {
            TemporalPayload::Duration(d) => Ok(d),
            _ => Err(NativeError::TypeError {
                name: CLASS,
                reason: "argument must be a Temporal.Duration".to_string(),
            }),
        }
    } else if let Some(s) = v.as_string(ctx.heap()) {
        temporal::Duration::from_utf8(s.to_lossy_string(ctx.heap()).as_bytes())
            .map_err(|e| temporal_err(e, CLASS))
    } else if v.is_object_type() {
        partial_from_object(ctx, *v)
    } else {
        Err(NativeError::TypeError {
            name: CLASS,
            reason: "argument must be a Temporal.Duration, partial-record, or ISO string"
                .to_string(),
        })
    }
}

pub fn partial_from_object(
    ctx: &mut NativeCtx<'_>,
    target: Value,
) -> Result<temporal::Duration, NativeError> {
    let fields = read_duration_fields(ctx, target, CLASS)?;
    temporal::Duration::from_partial_duration(partial_duration(fields, None))
        .map_err(|e| temporal_err(e, CLASS))
}

/// Fill missing units from an owned receiver for `with`. Keep inherited
/// integer units at full precision, including the two i128 fields.
fn partial_duration(
    fields: [Option<f64>; 10],
    base: Option<&temporal::Duration>,
) -> temporal::partial::PartialDuration {
    temporal::partial::PartialDuration {
        years: fields[0]
            .map(|n| n as i64)
            .or_else(|| base.map(temporal::Duration::years)),
        months: fields[1]
            .map(|n| n as i64)
            .or_else(|| base.map(temporal::Duration::months)),
        weeks: fields[2]
            .map(|n| n as i64)
            .or_else(|| base.map(temporal::Duration::weeks)),
        days: fields[3]
            .map(|n| n as i64)
            .or_else(|| base.map(temporal::Duration::days)),
        hours: fields[4]
            .map(|n| n as i64)
            .or_else(|| base.map(temporal::Duration::hours)),
        minutes: fields[5]
            .map(|n| n as i64)
            .or_else(|| base.map(temporal::Duration::minutes)),
        seconds: fields[6]
            .map(|n| n as i64)
            .or_else(|| base.map(temporal::Duration::seconds)),
        milliseconds: fields[7]
            .map(|n| n as i64)
            .or_else(|| base.map(temporal::Duration::milliseconds)),
        microseconds: fields[8]
            .map(|n| n as i128)
            .or_else(|| base.map(temporal::Duration::microseconds)),
        nanoseconds: fields[9]
            .map(|n| n as i128)
            .or_else(|| base.map(temporal::Duration::nanoseconds)),
    }
}

/// Read the shared duration bag once, preserving absent fields for Temporal.
/// The resulting slots are ordered from years through nanoseconds.
pub(crate) fn read_duration_fields(
    ctx: &mut NativeCtx<'_>,
    target: Value,
    class: &'static str,
) -> Result<[Option<f64>; 10], NativeError> {
    use crate::temporal::helpers::{get_option_value, to_integer_if_integral};
    ctx.scope(|mut scope| {
        let bag = scope.value(target);
        let mut fields = [None; 10];
        for (name, index) in [
            ("days", 3),
            ("hours", 4),
            ("microseconds", 8),
            ("milliseconds", 7),
            ("minutes", 5),
            ("months", 1),
            ("nanoseconds", 9),
            ("seconds", 6),
            ("weeks", 2),
            ("years", 0),
        ] {
            let current = scope.raw(bag);
            let value = get_option_value(scope.context(), current, name, class)?;
            if !value.is_undefined() {
                fields[index] = Some(to_integer_if_integral(
                    scope.context(),
                    &value,
                    class,
                    name,
                )?);
            }
        }
        Ok(fields)
    })
}

#[must_use]
pub fn load_property(temporal: JsTemporal, heap: &otter_gc::GcHeap, name: &str) -> Value {
    let d = match temporal.payload_clone(heap) {
        TemporalPayload::Duration(v) => v,
        _ => return Value::undefined(),
    };
    // Every field is a JS Number: i64-backed components can exceed
    // i32 (seconds up to ~2^53), so go through f64 uniformly.
    match name {
        "years" => Value::number_f64(d.years() as f64),
        "months" => Value::number_f64(d.months() as f64),
        "weeks" => Value::number_f64(d.weeks() as f64),
        "days" => Value::number_f64(d.days() as f64),
        "hours" => Value::number_f64(d.hours() as f64),
        "minutes" => Value::number_f64(d.minutes() as f64),
        "seconds" => Value::number_f64(d.seconds() as f64),
        "milliseconds" => Value::number_f64(d.milliseconds() as f64),
        "microseconds" => Value::number_f64(d.microseconds() as f64),
        "nanoseconds" => Value::number_f64(d.nanoseconds() as f64),
        "sign" => Value::number_i32(d.sign() as i32),
        "blank" => Value::boolean(d.is_zero()),
        _ => Value::undefined(),
    }
}

fn impl_to_string(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let dur = require_duration(ctx)?;
    let rounding = parse_to_string_rounding_options(args, 0, ctx, CLASS)?;
    let s = dur
        .as_temporal_string(rounding)
        .map_err(|e| temporal_err(e, CLASS))?;
    js_string_value(s, ctx)
}

fn impl_to_json(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    impl_to_string(ctx, ValueWindow::from(&[]))
}

/// Validate and copy the duration before any locale or option getter runs.
fn impl_to_locale_string(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let duration = require_duration(ctx)?;
    crate::intl::duration_format::duration_to_locale_string(ctx, &duration, args)
}

fn impl_value_of(_ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    Err(NativeError::TypeError {
        name: CLASS,
        reason: "Temporal.Duration has no `.valueOf` — use `compare`".to_string(),
    })
}

fn impl_add(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let lhs = require_duration(ctx)?;
    let rhs = duration_arg(ctx, &arg_or_undef(args, 0))?;
    let result = lhs.add(&rhs).map_err(|e| temporal_err(e, CLASS))?;
    let result = fp_normalize(&result).map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::Duration(result))
}

fn impl_subtract(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let lhs = require_duration(ctx)?;
    let rhs = duration_arg(ctx, &arg_or_undef(args, 0))?;
    let result = lhs.subtract(&rhs).map_err(|e| temporal_err(e, CLASS))?;
    let result = fp_normalize(&result).map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::Duration(result))
}

/// §7.5.14 AddDurations — the result record holds float64-representable
/// integers: every field re-rounds through ℝ(𝔽(v)), so a later
/// toString / compare never observes more precision than a JS Number
/// can carry.
pub(crate) fn fp_normalize(d: &temporal::Duration) -> temporal::TemporalResult<temporal::Duration> {
    temporal::Duration::new(
        d.years(),
        d.months(),
        d.weeks(),
        d.days(),
        d.hours(),
        d.minutes(),
        d.seconds(),
        d.milliseconds(),
        (d.microseconds() as f64) as i128,
        (d.nanoseconds() as f64) as i128,
    )
}

fn impl_negated(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let dur = require_duration(ctx)?;
    make_temporal(ctx, TemporalPayload::Duration(dur.negated()))
}

fn impl_abs(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let dur = require_duration(ctx)?;
    make_temporal(ctx, TemporalPayload::Duration(dur.abs()))
}

fn impl_total(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let dur = require_duration(ctx)?;
    // §7.3.23 totalOf: a string is the `unit` shorthand; an object
    // supplies `{ unit }`.
    let total_of = arg_or_undef(args, 0);
    // §7.3.23 reads `relativeTo` before `unit` for an options object.
    let (unit_name, relative_to) = if let Some(s) = total_of.as_string(ctx.heap()) {
        (s.to_lossy_string(ctx.heap()), None)
    } else if total_of.is_object_type() {
        let rel = crate::temporal::helpers::get_option_value(ctx, total_of, "relativeTo", CLASS)?;
        let relative_to = parse_relative_to_value(ctx, rel)?;
        let unit_name =
            crate::temporal::helpers::read_option_string(ctx, args.argument(0), "unit", CLASS)?
                .ok_or_else(|| NativeError::RangeError {
                    name: CLASS,
                    reason: "options must include a `unit` string".to_string(),
                })?;
        (unit_name, relative_to)
    } else {
        return Err(NativeError::TypeError {
            name: CLASS,
            reason: "total() requires a unit string or { unit } options".to_string(),
        });
    };
    let unit =
        temporal::options::Unit::from_str(&unit_name).map_err(|_| NativeError::RangeError {
            name: CLASS,
            reason: "unknown duration unit".to_string(),
        })?;
    let total = dur
        .total(unit, relative_to)
        .map_err(|e| temporal_err(e, CLASS))?;
    Ok(Value::number_f64(total.as_inner()))
}

fn impl_with(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let dur = require_duration(ctx)?;
    let arg = arg_or_undef(args, 0);
    if !arg.is_object_type() {
        return Err(NativeError::TypeError {
            name: CLASS,
            reason: "with() requires a Temporal.Duration-like object".to_string(),
        });
    }
    let fields = read_duration_fields(ctx, arg, CLASS)?;
    if fields.iter().all(Option::is_none) {
        return Err(NativeError::TypeError {
            name: CLASS,
            reason: "with() requires at least one duration field".to_string(),
        });
    }
    let result = temporal::Duration::from_partial_duration(partial_duration(fields, Some(&dur)))
        .map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::Duration(result))
}

/// Parse the `relativeTo` option from a rounding/total options
/// argument into a [`temporal::options::RelativeTo`]. Accepts a
/// `Temporal.PlainDate`/`PlainDateTime`/`ZonedDateTime`, an ISO
/// string, or a property bag (`timeZone` present → zoned).
fn parse_relative_to(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    index: usize,
) -> Result<Option<temporal::options::RelativeTo>, NativeError> {
    let v = arg_or_undef(args, index);
    if !v.is_object_type() {
        return Ok(None);
    }
    let rel = crate::temporal::helpers::get_option_value(ctx, v, "relativeTo", CLASS)?;
    parse_relative_to_value(ctx, rel)
}

/// Dispatch an already-read `relativeTo` value (§ToRelativeTemporalObject):
/// `undefined` → `None`; a date/date-time/zoned Temporal instance, an ISO
/// string, or a property bag (`timeZone` present → zoned).
fn parse_relative_to_value(
    ctx: &mut NativeCtx<'_>,
    rel: Value,
) -> Result<Option<temporal::options::RelativeTo>, NativeError> {
    if rel.is_undefined() {
        return Ok(None);
    }
    if let Some(t) = rel.as_temporal(ctx.heap()) {
        return match t.payload_clone(ctx.heap()) {
            TemporalPayload::PlainDate(pd) => Ok(Some(pd.into())),
            TemporalPayload::PlainDateTime(pdt) => Ok(Some(pdt.to_plain_date().into())),
            TemporalPayload::ZonedDateTime(zdt) => Ok(Some(zdt.into())),
            _ => Err(NativeError::TypeError {
                name: CLASS,
                reason: "relativeTo must be a date, date-time, or zoned-date-time".to_string(),
            }),
        };
    }
    if let Some(s) = rel.as_string(ctx.heap()) {
        return temporal::options::RelativeTo::try_from_str(&s.to_lossy_string(ctx.heap()))
            .map(Some)
            .map_err(|e| temporal_err(e, CLASS));
    }
    if rel.is_object_type() {
        // §ToRelativeTemporalObject property bag — one alphabetical
        // pass over the date-time keys with `offset` and `timeZone`
        // interleaved, then the timeZone value picks the zoned or
        // plain interpretation.
        let prepared = prepare_fields(ctx, rel, None, FieldSet::Zoned, CLASS)?;
        let calendar = prepared.calendar;
        let fields = prepared.fields;
        let offset = prepared.offset;
        let Some(tz) = prepared.time_zone else {
            let partial = temporal::partial::PartialDate {
                calendar_fields: fields.calendar_fields,
                calendar,
            };
            let pd = temporal::PlainDate::from_partial(
                partial,
                Some(temporal::options::Overflow::Constrain),
            )
            .map_err(|e| temporal_err(e, CLASS))?;
            return Ok(Some(pd.into()));
        };
        let mut partial = temporal::partial::PartialZonedDateTime::new()
            .with_calendar_fields(fields.calendar_fields)
            .with_time(fields.time)
            .with_timezone(Some(tz));
        partial.calendar = calendar;
        if let Some(o) = offset {
            partial = partial.with_offset(o);
        }
        let zdt = temporal::ZonedDateTime::from_partial(
            partial,
            None,
            None,
            Some(temporal::options::OffsetDisambiguation::Reject),
        )
        .map_err(|e| temporal_err(e, CLASS))?;
        return Ok(Some(zdt.into()));
    }
    Err(NativeError::TypeError {
        name: CLASS,
        reason: "relativeTo must be a date, date-time, zoned-date-time, string, or object"
            .to_string(),
    })
}

/// Read `Temporal.Duration.prototype.round` options in the exact spec
/// order (largestUnit, relativeTo, roundingIncrement, roundingMode,
/// smallestUnit) through getter/Proxy-aware [[Get]]s, returning the
/// rounding options together with the parsed `relativeTo`.
fn parse_duration_round_options(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<
    (
        temporal::options::RoundingOptions,
        Option<temporal::options::RelativeTo>,
    ),
    NativeError,
> {
    use crate::temporal::helpers::{read_option_string, read_rounding_increment};
    use core::str::FromStr;
    let v = args.argument(0);
    let mut options = temporal::options::RoundingOptions::default();
    if let Some(s) = v.as_string(ctx.heap()) {
        let name = s.to_lossy_string(ctx.heap());
        options.smallest_unit = Some(temporal::options::Unit::from_str(&name).map_err(|_| {
            NativeError::RangeError {
                name: CLASS,
                reason: "invalid smallest-unit shorthand".to_string(),
            }
        })?);
        return Ok((options, None));
    }
    // round() requires its argument — `undefined` is a TypeError.
    if !v.is_object_type() {
        return Err(NativeError::TypeError {
            name: CLASS,
            reason: "round() requires an options object or smallest-unit string".to_string(),
        });
    }
    let mut largest_given = false;
    if let Some(name) = read_option_string(ctx, args.argument(0), "largestUnit", CLASS)? {
        largest_given = true;
        options.largest_unit = Some(temporal::options::Unit::from_str(&name).map_err(|_| {
            NativeError::RangeError {
                name: CLASS,
                reason: "invalid `largestUnit`".to_string(),
            }
        })?);
    }
    let rel =
        crate::temporal::helpers::get_option_value(ctx, args.argument(0), "relativeTo", CLASS)?;
    let relative_to = parse_relative_to_value(ctx, rel)?;
    if let Some(incr) = read_rounding_increment(ctx, args.argument(0), CLASS)? {
        options.increment = Some(incr);
    }
    if let Some(name) = read_option_string(ctx, args.argument(0), "roundingMode", CLASS)? {
        options.rounding_mode = Some(temporal::options::RoundingMode::from_str(&name).map_err(
            |_| NativeError::RangeError {
                name: CLASS,
                reason: "invalid `roundingMode`".to_string(),
            },
        )?);
    }
    if let Some(name) = read_option_string(ctx, args.argument(0), "smallestUnit", CLASS)? {
        options.smallest_unit = Some(temporal::options::Unit::from_str(&name).map_err(|_| {
            NativeError::RangeError {
                name: CLASS,
                reason: "invalid `smallestUnit`".to_string(),
            }
        })?);
    }
    // §7.3.22 step 10 — an options bag with neither `largestUnit` nor
    // `smallestUnit` is a RangeError (after every read fired). The
    // temporal default carries `largest_unit: Auto`, so explicit
    // presence is tracked separately.
    if options.smallest_unit.is_none() && !largest_given {
        return Err(NativeError::RangeError {
            name: CLASS,
            reason: "round() requires either largestUnit or smallestUnit".to_string(),
        });
    }
    Ok((options, relative_to))
}

fn impl_round(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let dur = require_duration(ctx)?;
    let (options, relative_to) = parse_duration_round_options(ctx, args)?;
    let result = dur
        .round(options, relative_to)
        .map_err(|e| temporal_err(e, CLASS))?;
    let result = fp_normalize(&result).map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::Duration(result))
}

fn duration_arg(ctx: &mut NativeCtx<'_>, v: &Value) -> Result<temporal::Duration, NativeError> {
    if let Some(t) = v.as_temporal(ctx.heap()) {
        match t.payload_clone(ctx.heap()) {
            TemporalPayload::Duration(d) => Ok(d),
            _ => Err(NativeError::TypeError {
                name: CLASS,
                reason: "must be a Temporal.Duration".to_string(),
            }),
        }
    } else if v.is_object_type() {
        partial_from_object(ctx, *v)
    } else if let Some(s) = v.as_string(ctx.heap()) {
        temporal::Duration::from_utf8(s.to_lossy_string(ctx.heap()).as_bytes())
            .map_err(|e| temporal_err(e, CLASS))
    } else {
        Err(NativeError::TypeError {
            name: CLASS,
            reason: "must be a Temporal.Duration, ISO string, or duration-like object".to_string(),
        })
    }
}

/// Generate a `Temporal.Duration.prototype` accessor getter. Each
/// getter re-validates the receiver through [`require_duration`] so a
/// branding `TypeError` is thrown when `this` is not a Duration, then
/// returns the corresponding field as a [`Value`].
macro_rules! duration_getter {
    ($fn:ident, $d:ident => $val:expr) => {
        fn $fn(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
            let $d = require_duration(ctx)?;
            Ok($val)
        }
    };
}

duration_getter!(get_years, d => Value::number_i32(d.years() as i32));
duration_getter!(get_months, d => Value::number_i32(d.months() as i32));
duration_getter!(get_weeks, d => Value::number_i32(d.weeks() as i32));
duration_getter!(get_days, d => Value::number_i32(d.days() as i32));
duration_getter!(get_hours, d => Value::number_i32(d.hours() as i32));
duration_getter!(get_minutes, d => Value::number_i32(d.minutes() as i32));
duration_getter!(get_seconds, d => Value::number_i32(d.seconds() as i32));
duration_getter!(get_milliseconds, d => Value::number_i32(d.milliseconds() as i32));
duration_getter!(get_microseconds, d => Value::number_f64(d.microseconds() as f64));
duration_getter!(get_nanoseconds, d => Value::number_f64(d.nanoseconds() as f64));
duration_getter!(get_sign, d => Value::number_i32(d.sign() as i32));
duration_getter!(get_blank, d => Value::boolean(d.is_zero()));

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

pub static DURATION_PROTOTYPE_METHODS: &[MethodSpec] = &[
    method("toString", 0, impl_to_string),
    method("toLocaleString", 0, impl_to_locale_string),
    method("toJSON", 0, impl_to_json),
    method("valueOf", 0, impl_value_of),
    method("add", 1, impl_add),
    method("subtract", 1, impl_subtract),
    method("negated", 0, impl_negated),
    method("abs", 0, impl_abs),
    method("with", 1, impl_with),
    method("round", 1, impl_round),
    method("total", 1, impl_total),
];

otter_macros::couch! {
    name = "Duration",
    feature = CORE,
    intrinsic = DurationIntrinsic,
    constructor = (length = 0, call = construct),
    statics = {
        "from"    / 1 => from,
        "compare" / 2 => compare,
    },
    prototype = {
        method_specs = [DURATION_PROTOTYPE_METHODS],
        accessors = [
            ("years",        get = get_years),
            ("months",       get = get_months),
            ("weeks",        get = get_weeks),
            ("days",         get = get_days),
            ("hours",        get = get_hours),
            ("minutes",      get = get_minutes),
            ("seconds",      get = get_seconds),
            ("milliseconds", get = get_milliseconds),
            ("microseconds", get = get_microseconds),
            ("nanoseconds",  get = get_nanoseconds),
            ("sign",         get = get_sign),
            ("blank",        get = get_blank),
        ],
    },
    install_on = crate::temporal::native_dispatch::temporal_host,
    string_tag = "Temporal.Duration",
}
