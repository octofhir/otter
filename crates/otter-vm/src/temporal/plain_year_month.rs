//! `Temporal.PlainYearMonth` — calendar year+month (`YYYY-MM`).
//!
//! # See also
//! - <https://tc39.es/proposal-temporal/#sec-temporal-plainyearmonth-objects>

#![allow(missing_docs)]

use crate::ValueWindow;
use crate::js_surface::{Attr, MethodSpec};
use crate::native_function::NativeCall;
use crate::temporal::duration::partial_from_object;
use crate::temporal::helpers::parse_overflow;
use crate::temporal::helpers::{FieldSet, prepare_fields};
use crate::temporal::helpers::{
    arg_or_undef, arg_to_calendar, clamp_to_u8, js_string_value, make_temporal,
    parse_difference_settings, parse_display_calendar, require_construct, require_plain_year_month,
    str_or_undef, temporal_err, to_integer_with_truncation,
};
use crate::temporal::payload::{JsTemporal, TemporalPayload};
use crate::{NativeCtx, NativeError, Value};

const CLASS: &str = "Temporal.PlainYearMonth";

pub fn construct(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    require_construct(ctx, CLASS)?;
    let year = to_integer_with_truncation(ctx, &arg_or_undef(args, 0), CLASS, "isoYear")? as i32;
    let month_f = to_integer_with_truncation(ctx, &arg_or_undef(args, 1), CLASS, "isoMonth")?;
    let calendar = arg_to_calendar(args, 2, ctx.heap(), CLASS)?;
    let ref_day_v = arg_or_undef(args, 3);
    let ref_day = if ref_day_v.is_undefined() {
        None
    } else {
        let n = to_integer_with_truncation(ctx, &ref_day_v, CLASS, "referenceISODay")?;
        Some(clamp_to_u8(n, CLASS, "referenceISODay")?)
    };
    let month = clamp_to_u8(month_f, CLASS, "isoMonth")?;
    let pym = temporal::PlainYearMonth::try_new(year, month, ref_day, calendar)
        .map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::PlainYearMonth(pym))
}

fn from(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let pym = parse_pym_arg_with_overflow(ctx, &arg_or_undef(args, 0), Some(args))?;
    make_temporal(ctx, TemporalPayload::PlainYearMonth(pym))
}

fn compare(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let a = parse_pym_arg(ctx, &arg_or_undef(args, 0))?;
    let b = parse_pym_arg(ctx, &arg_or_undef(args, 1))?;
    let n = match a.compare_iso(&b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    };
    Ok(Value::number_i32(n))
}

fn parse_pym_arg(
    ctx: &mut NativeCtx<'_>,
    v: &Value,
) -> Result<temporal::PlainYearMonth, NativeError> {
    parse_pym_arg_with_overflow(ctx, v, None)
}

fn parse_pym_arg_with_overflow(
    ctx: &mut NativeCtx<'_>,
    v: &Value,
    overflow_opts: Option<ValueWindow<'_>>,
) -> Result<temporal::PlainYearMonth, NativeError> {
    if let Some(t) = v.as_temporal(ctx.heap()) {
        // A date-bearing Temporal instance re-resolves through its
        // calendar slot and slot-backed fields — the spec reads run
        // the instance's own native getters, so the direct extraction
        // is unobservable and equivalent.
        let date = match t.payload_clone(ctx.heap()) {
            TemporalPayload::PlainYearMonth(pym) => {
                if let Some(args) = overflow_opts {
                    parse_overflow(ctx, args, 1)?;
                }
                return Ok(pym);
            }
            TemporalPayload::PlainDate(pd) => pd,
            TemporalPayload::PlainDateTime(pdt) => pdt.to_plain_date(),
            TemporalPayload::ZonedDateTime(zdt) => zdt.to_plain_date(),
            _ => {
                return Err(NativeError::TypeError {
                    name: CLASS,
                    reason: "argument must be a Temporal.PlainYearMonth".to_string(),
                });
            }
        };
        let overflow = match overflow_opts {
            Some(args) => parse_overflow(ctx, args, 1)?,
            None => None,
        };
        let fields = temporal::fields::YearMonthCalendarFields {
            year: Some(date.year()),
            month: None,
            month_code: Some(date.month_code()),
            era: date
                .era()
                .and_then(|e| temporal::TinyAsciiStr::<19>::try_from_str(e.as_str()).ok()),
            era_year: date.era_year(),
        };
        let partial = temporal::partial::PartialYearMonth {
            calendar_fields: fields,
            calendar: date.calendar().clone(),
        };
        temporal::PlainYearMonth::from_partial(partial, overflow)
            .map_err(|e| temporal_err(e, CLASS))
    } else if v.is_object_type() {
        let prepared = prepare_fields(ctx, *v, None, FieldSet::YearMonth, CLASS)?;
        let fields = prepared.year_month();
        let calendar = prepared.calendar;
        let overflow = match overflow_opts {
            Some(args) => parse_overflow(ctx, args, 1)?,
            None => None,
        };
        let partial = temporal::partial::PartialYearMonth {
            calendar_fields: fields,
            calendar,
        };
        temporal::PlainYearMonth::from_partial(partial, overflow)
            .map_err(|e| temporal_err(e, CLASS))
    } else if let Some(s) = v.as_string(ctx.heap()) {
        let pym = temporal::PlainYearMonth::from_utf8(s.to_lossy_string(ctx.heap()).as_bytes())
            .map_err(|e| temporal_err(e, CLASS))?;
        if let Some(args) = overflow_opts {
            parse_overflow(ctx, args, 1)?;
        }
        Ok(pym)
    } else {
        Err(NativeError::TypeError {
            name: CLASS,
            reason:
                "argument must be a Temporal.PlainYearMonth, ISO string, or year-month-like object"
                    .to_string(),
        })
    }
}

pub fn load_property(temporal: JsTemporal, heap: &mut otter_gc::GcHeap, name: &str) -> Value {
    let pym = match temporal.payload_clone(heap) {
        TemporalPayload::PlainYearMonth(v) => v,
        _ => return Value::undefined(),
    };
    match name {
        "year" => Value::number_i32(pym.year()),
        "month" => Value::number_i32(pym.month() as i32),
        "monthCode" => str_or_undef(pym.month_code().as_str(), heap),
        "daysInMonth" => Value::number_i32(pym.days_in_month() as i32),
        "daysInYear" => Value::number_i32(pym.days_in_year() as i32),
        "monthsInYear" => Value::number_i32(pym.months_in_year() as i32),
        "inLeapYear" => Value::boolean(pym.in_leap_year()),
        "era" => pym
            .era()
            .map_or(Value::undefined(), |era| str_or_undef(era.as_str(), heap)),
        "eraYear" => pym.era_year().map_or(Value::undefined(), Value::number_i32),
        "calendarId" => str_or_undef(pym.calendar().identifier(), heap),
        _ => Value::undefined(),
    }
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

fn impl_to_string(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let pym = require_plain_year_month(ctx)?;
    let display = parse_display_calendar(args, 0, ctx, CLASS)?;
    let s = pym.to_ixdtf_string(display);
    js_string_value(s, ctx)
}

fn impl_to_json(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    impl_to_string(ctx, ValueWindow::from(&[]))
}

fn impl_value_of(_ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    Err(NativeError::TypeError {
        name: CLASS,
        reason: "Temporal.PlainYearMonth has no `.valueOf` — use `compare` or `equals`".to_string(),
    })
}

fn impl_add(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let pym = require_plain_year_month(ctx)?;
    let dur = duration_arg(ctx, &arg_or_undef(args, 0))?;
    let overflow = parse_overflow(ctx, args, 1)?.unwrap_or(temporal::options::Overflow::Constrain);
    let result = pym
        .add(&dur, overflow)
        .map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::PlainYearMonth(result))
}

fn impl_subtract(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let pym = require_plain_year_month(ctx)?;
    let dur = duration_arg(ctx, &arg_or_undef(args, 0))?;
    let overflow = parse_overflow(ctx, args, 1)?.unwrap_or(temporal::options::Overflow::Constrain);
    let result = pym
        .subtract(&dur, overflow)
        .map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::PlainYearMonth(result))
}

fn impl_equals(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let pym = require_plain_year_month(ctx)?;
    let other = parse_pym_arg(ctx, &arg_or_undef(args, 0))?;
    Ok(Value::boolean(
        pym.compare_iso(&other) == std::cmp::Ordering::Equal
            && pym.calendar().identifier() == other.calendar().identifier(),
    ))
}

fn impl_until(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let pym = require_plain_year_month(ctx)?;
    let other = parse_pym_arg(ctx, &arg_or_undef(args, 0))?;
    let settings = parse_difference_settings(args, 1, ctx, CLASS)?;
    let result = pym
        .until(&other, settings)
        .map_err(|e| temporal_err(e, CLASS))?;
    let result =
        crate::temporal::duration::fp_normalize(&result).map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::Duration(result))
}

fn impl_since(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let pym = require_plain_year_month(ctx)?;
    let other = parse_pym_arg(ctx, &arg_or_undef(args, 0))?;
    let settings = parse_difference_settings(args, 1, ctx, CLASS)?;
    let result = pym
        .since(&other, settings)
        .map_err(|e| temporal_err(e, CLASS))?;
    let result =
        crate::temporal::duration::fp_normalize(&result).map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::Duration(result))
}

fn impl_with(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let pym = require_plain_year_month(ctx)?;
    let arg = arg_or_undef(args, 0);
    // §RejectObjectWithCalendarOrTimeZone: a plain fields object, not a
    // Temporal instance.
    if !arg.is_object_type() || arg.as_temporal(ctx.heap()).is_some() {
        return Err(NativeError::TypeError {
            name: CLASS,
            reason: "first argument must be a plain object".to_string(),
        });
    }
    crate::temporal::helpers::reject_temporal_like_keys(ctx, args, CLASS)?;
    let calendar = pym.calendar().clone();
    let fields = prepare_fields(
        ctx,
        args.argument(0),
        Some(calendar),
        FieldSet::YearMonth,
        CLASS,
    )?
    .year_month();
    // §GetOptionsObject — runs AFTER the fields object's reads (a
    // primitive options argument still observes every field [[Get]]).
    let options = arg_or_undef(args, 1);
    if !options.is_undefined() && !options.is_object_type() {
        return Err(NativeError::TypeError {
            name: CLASS,
            reason: "options must be an object or undefined".to_string(),
        });
    }
    let overflow = parse_overflow(ctx, args, 1)?;
    let result = pym
        .with(fields, overflow)
        .map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::PlainYearMonth(result))
}

fn impl_to_plain_date(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let pym = require_plain_year_month(ctx)?;
    let arg = arg_or_undef(args, 0);
    if !arg.is_object_type() || arg.as_temporal(ctx.heap()).is_some() {
        return Err(NativeError::TypeError {
            name: CLASS,
            reason: "first argument must be a plain object with a `day` field".to_string(),
        });
    }
    // §PrepareCalendarFields with only the day unit — nothing else is
    // read.
    let mut day_fields = temporal::fields::CalendarFields::default();
    if let Some(v) = crate::temporal::helpers::read_partial_integer(ctx, arg, "day", CLASS)? {
        if v < 1 {
            return Err(NativeError::RangeError {
                name: CLASS,
                reason: "day must be a positive integer".to_string(),
            });
        }
        day_fields.day = Some(v.min(u8::MAX as i64) as u8);
    }
    let result = pym
        .to_plain_date(Some(day_fields))
        .map_err(|e| temporal_err(e, CLASS))?;
    make_temporal(ctx, TemporalPayload::PlainDate(result))
}

/// Generate a `Temporal.PlainYearMonth.prototype` accessor getter,
/// re-validating the receiver via [`require_plain_year_month`]
/// (branding `TypeError`). The heap arm exposes `&mut GcHeap`.
macro_rules! plain_year_month_getter {
    ($fn:ident, $pym:ident => $val:expr) => {
        fn $fn(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
            let $pym = require_plain_year_month(ctx)?;
            Ok($val)
        }
    };
    ($fn:ident, $pym:ident, $heap:ident => $val:expr) => {
        fn $fn(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
            let $pym = require_plain_year_month(ctx)?;
            let $heap = ctx.heap_mut();
            Ok($val)
        }
    };
}

plain_year_month_getter!(get_year, pym => Value::number_i32(pym.year()));
plain_year_month_getter!(get_month, pym => Value::number_i32(pym.month() as i32));
plain_year_month_getter!(get_month_code, pym, heap => str_or_undef(pym.month_code().as_str(), heap));
plain_year_month_getter!(get_days_in_month, pym => Value::number_i32(pym.days_in_month() as i32));
plain_year_month_getter!(get_days_in_year, pym => Value::number_i32(pym.days_in_year() as i32));
plain_year_month_getter!(get_months_in_year, pym => Value::number_i32(pym.months_in_year() as i32));
plain_year_month_getter!(get_in_leap_year, pym => Value::boolean(pym.in_leap_year()));
plain_year_month_getter!(get_era, pym, heap => pym
    .era()
    .map_or(Value::undefined(), |era| str_or_undef(era.as_str(), heap)));
plain_year_month_getter!(get_era_year, pym => pym
    .era_year()
    .map_or(Value::undefined(), Value::number_i32));
plain_year_month_getter!(get_calendar_id, pym, heap => str_or_undef(pym.calendar().identifier(), heap));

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

pub static PLAIN_YEAR_MONTH_PROTOTYPE_METHODS: &[MethodSpec] = &[
    method("toString", 0, impl_to_string),
    method("toLocaleString", 0, impl_to_locale_string),
    method("toJSON", 0, impl_to_json),
    method("valueOf", 0, impl_value_of),
    method("add", 1, impl_add),
    method("subtract", 1, impl_subtract),
    method("equals", 1, impl_equals),
    method("until", 1, impl_until),
    method("since", 1, impl_since),
    method("with", 1, impl_with),
    method("toPlainDate", 1, impl_to_plain_date),
];

otter_macros::couch! {
    name = "PlainYearMonth",
    feature = CORE,
    intrinsic = PlainYearMonthIntrinsic,
    constructor = (length = 2, call = construct),
    statics = {
        "from"    / 1 => from,
        "compare" / 2 => compare,
    },
    prototype = {
        method_specs = [PLAIN_YEAR_MONTH_PROTOTYPE_METHODS],
        accessors = [
            ("calendarId",  get = get_calendar_id),
            ("era",         get = get_era),
            ("eraYear",     get = get_era_year),
            ("year",        get = get_year),
            ("month",       get = get_month),
            ("monthCode",   get = get_month_code),
            ("daysInMonth", get = get_days_in_month),
            ("daysInYear",  get = get_days_in_year),
            ("monthsInYear", get = get_months_in_year),
            ("inLeapYear",  get = get_in_leap_year),
        ],
    },
    install_on = crate::temporal::native_dispatch::temporal_host,
    string_tag = "Temporal.PlainYearMonth",
}

/// §sec-temporal.*.prototype.tolocalestring — brand-checks the receiver,
/// then (absent the Intl formatting data path) renders the same canonical
/// string as `toString`.
fn impl_to_locale_string(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    // §Temporal.*.prototype.toLocaleString renders through a freshly
    // constructed DateTimeFormat so the output matches
    // `new Intl.DateTimeFormat(locales, options).format(this)`.
    let _ = require_plain_year_month(ctx)?;
    let receiver = ctx.this_value().get();
    crate::intl::date_time_format::temporal_to_locale_string(
        ctx,
        receiver,
        crate::temporal::helpers::arg_or_undef(args, 0),
        crate::temporal::helpers::arg_or_undef(args, 1),
    )
}
