//! `Date(...)` / `Date.<static>(...)` dispatcher per ECMA-262
//! §21.4.2 / §21.4.3. Routed through
//! [`crate::otter_bytecode::Op::DateCall`] by the compiler and
//! through the `Date` native constructor installed by
//! [`crate::bootstrap`].
//!
//! # Contents
//! - [`call`] — main entry point. Allocates a fresh Date instance
//!   (`Value::Object` with the `[[DateValue]]` internal slot) for
//!   the `Construct` method; returns `Value::Number` for the
//!   `Now` / `Parse` / `UTC` statics.
//! - [`construct_time_value`] — pure helper that derives the time
//!   value for `new Date(...)` from its arguments.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-date-constructor>
//! - <https://tc39.es/ecma262/#sec-date.now>
//! - <https://tc39.es/ecma262/#sec-date.parse>
//! - <https://tc39.es/ecma262/#sec-date.utc>

use crate::ValueWindow;
use otter_gc::GcHeap;
use otter_gc::heap::RootSlotVisitor;

use super::make_date;
use crate::object::{self, JsObject};
use crate::{Value, VmError};

/// Dispatch `Date(...)` ([`otter_bytecode::method_id::DateMethod::Construct`])
/// / `Date.<method>(...)`. Routes the typed
/// [`otter_bytecode::method_id::DateMethod`] emitted by the
/// compiler.
///
/// `prototype` is the realm's `%Date.prototype%` (resolved by the
/// caller via [`crate::Interpreter::constructor_prototype_value`]).
/// Construct allocates a fresh ordinary object, sets its
/// `[[Prototype]]` to that handle, and installs the time value
/// in the `[[DateValue]]` slot.
///
/// # Errors
/// - [`VmError::OutOfMemory`] if allocation of the instance fails.
///
/// # Spec
/// - <https://tc39.es/ecma262/#sec-date-constructor>
pub fn call(
    zone: &mut crate::date::LocalTimeZone,
    method: otter_bytecode::method_id::DateMethod,
    args: ValueWindow<'_>,
    heap: &mut GcHeap,
    prototype: Option<JsObject>,
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<Value, VmError> {
    use otter_bytecode::method_id::DateMethod as M;
    match method {
        // §21.4.2 — `new Date(...)`. Forms:
        //   - 0 args: now.
        //   - 1 arg (string): parse via Date.parse.
        //   - 1 arg (number / Date / Object-with-[[DateValue]]):
        //     epoch ms (Date / wrapper) or ToPrimitive→Number for
        //     ordinary objects.
        //   - 2+ args: (year, month, day?, hr?, min?, sec?, ms?).
        M::Construct => {
            let time = construct_time_value(zone, args, heap);
            let oom = |err: otter_gc::OutOfMemory| VmError::OutOfMemory {
                requested_bytes: err.requested_bytes(),
                heap_limit_bytes: err.heap_limit_bytes(),
            };
            let root = object::root_for_prototype(
                heap,
                prototype,
                object::ShapeState::ORDINARY,
                external_visit,
            )
            .map_err(oom)?;
            let mut obj =
                object::alloc_object_with_roots(heap, root, external_visit).map_err(oom)?;
            object::set_date_data(&mut obj, heap, time);
            Ok(Value::object(obj))
        }
        M::Now | M::Parse | M::UTC => call_static(zone, method, args, heap),
    }
}

/// Non-allocating Date statics. Used by the NativeFunction
/// wrappers installed on the global `Date` constructor (which
/// cannot easily reach the GC heap from inside a `NativeCtx`
/// without re-entering the interpreter).
///
/// # Spec
/// - <https://tc39.es/ecma262/#sec-date.now>
/// - <https://tc39.es/ecma262/#sec-date.parse>
/// - <https://tc39.es/ecma262/#sec-date.utc>
pub fn call_static(
    zone: &mut crate::date::LocalTimeZone,
    method: otter_bytecode::method_id::DateMethod,
    args: ValueWindow<'_>,
    heap: &otter_gc::GcHeap,
) -> Result<Value, VmError> {
    use otter_bytecode::method_id::DateMethod as M;
    match method {
        // §21.4.3.1 Date.now() — current epoch ms as a Number.
        M::Now => Ok(Value::number_f64(zone.now_ms())),
        // §21.4.3.2 Date.parse(str).
        M::Parse => {
            let Some(s) = args.first().and_then(|v| v.as_string(heap)) else {
                return Ok(Value::number_f64(f64::NAN));
            };
            Ok(Value::number_f64(parse_date(
                zone,
                &s.to_lossy_string(heap),
            )))
        }
        // §21.4.3.4 Date.UTC(year, month, day?, …).
        M::UTC => {
            if args.is_empty() {
                return Ok(Value::number_f64(f64::NAN));
            }
            let year = year_with_two_digit_rule(number_arg(args, 0));
            let month = number_or(args, 1, 0.0);
            let day = number_or(args, 2, 1.0);
            let hours = number_or(args, 3, 0.0);
            let minutes = number_or(args, 4, 0.0);
            let seconds = number_or(args, 5, 0.0);
            let ms = number_or(args, 6, 0.0);
            Ok(Value::number_f64(make_date(
                year, month, day, hours, minutes, seconds, ms,
            )))
        }
        // Construct is allocating — must go through `call(...)`.
        M::Construct => Err(VmError::InvalidOperand),
    }
}

/// Derive the time value (epoch ms) for `new Date(...)`. Pure
/// function of the arguments + heap (only read for the
/// 1-argument-is-Object case, where we inspect the `[[DateValue]]`
/// slot).
///
/// # Spec
/// - <https://tc39.es/ecma262/#sec-date>
pub fn construct_time_value(
    zone: &mut crate::date::LocalTimeZone,
    args: ValueWindow<'_>,
    heap: &GcHeap,
) -> f64 {
    match args.len() {
        0 => zone.now_ms(),
        1 => {
            let v = &args.at(0);
            if let Some(s) = v.as_string(heap) {
                parse_date(zone, &s.to_lossy_string(heap))
            } else if let Some(n) = v.as_number() {
                n.as_f64()
            } else if let Some(o) = v.as_object() {
                // §21.4.2.2 step 3.b — if value has [[DateValue]],
                // use that. Other objects fall back to
                // ToPrimitive→Number; primitive coercion outside
                // the fast path lands as NaN here.
                object::date_data(o, heap).unwrap_or(f64::NAN)
            } else if let Some(b) = v.as_boolean() {
                if b { 1.0 } else { 0.0 }
            } else if v.is_null() {
                0.0
            } else {
                f64::NAN
            }
        }
        _ => {
            let year = year_with_two_digit_rule(number_arg(args, 0));
            let month = number_arg(args, 1);
            let day = number_or(args, 2, 1.0);
            let hours = number_or(args, 3, 0.0);
            let minutes = number_or(args, 4, 0.0);
            let seconds = number_or(args, 5, 0.0);
            let ms = number_or(args, 6, 0.0);
            super::make_local_date(zone, year, month, day, hours, minutes, seconds, ms)
        }
    }
}

/// §21.4.2.1 step 4.b — `Date(year, month, ...)` and `Date.UTC`
/// remap integer years in `0..=99` to `1900 + year`. `setFullYear`
/// / `setUTCFullYear` / `MakeDay` itself do **not** apply this
/// fixup, so it lives in the constructor / UTC paths only.
fn year_with_two_digit_rule(year: f64) -> f64 {
    if !year.is_finite() {
        return year;
    }
    let int = year.trunc();
    if (0.0..=99.0).contains(&int) {
        int + 1900.0
    } else {
        year
    }
}

fn number_arg(args: ValueWindow<'_>, idx: usize) -> f64 {
    let v = args.get(idx);
    if let Some(n) = v.and_then(|v| v.as_number()) {
        n.as_f64()
    } else if let Some(b) = v.and_then(|v| v.as_boolean()) {
        if b { 1.0 } else { 0.0 }
    } else if v.is_some_and(|v| v.is_null()) {
        0.0
    } else {
        f64::NAN
    }
}

fn number_or(args: ValueWindow<'_>, idx: usize, default: f64) -> f64 {
    if idx >= args.len() {
        return default;
    }
    number_arg(args, idx)
}

/// Parse an ISO 8601 / RFC 3339 date string per §21.4.1.18 — covers
/// the common `YYYY-MM-DDTHH:MM:SS[.sss][Z|±HH:MM]` shape and the
/// date-only form `YYYY-MM-DD`. Returns `NaN` for malformed input.
fn parse_date(zone: &mut crate::date::LocalTimeZone, input: &str) -> f64 {
    let s = input.trim();
    if s.is_empty() {
        return f64::NAN;
    }
    if let Some(ms) = parse_legacy_date_string(s) {
        return ms;
    }
    // Date portion: YYYY-MM-DD (year may be ±YYYYYY).
    //
    // §21.4.3.2 — a `T` separator selects the Date Time String Format
    // exactly: every field is fixed-width and the only offsets are `Z`
    // and `±HH:MM`. A space separator instead selects the
    // implementation-defined W3C NOTE-datetime reading every engine
    // accepts, where fields may be one or two digits and the offset may
    // also be `±HH` or `±HHMM`.
    let (date_part, rest) = split_at_first(s, &['T', ' ']);
    let iso_strict = date_part.len() < s.len() && s.as_bytes()[date_part.len()] == b'T';
    let (year, month, day) = match parse_date_components(date_part, iso_strict) {
        Some(v) => v,
        None => return f64::NAN,
    };
    let mut hour: f64 = 0.0;
    let mut minute: f64 = 0.0;
    let mut second: f64 = 0.0;
    let mut ms: f64 = 0.0;
    let mut offset_minutes: i64 = 0;
    if let Some(time_part) = rest {
        // Trim any trailing `Z` / `+HH:MM` / `-HH:MM` offset.
        let (time_body, offset) = split_offset(time_part);
        let parts: Vec<&str> = time_body.splitn(3, ':').collect();
        if parts.len() < 2 {
            return f64::NAN;
        }
        if iso_strict && (!is_fixed_digits(parts[0], 2) || !is_fixed_digits(parts[1], 2)) {
            return f64::NAN;
        }
        hour = parts[0].parse::<f64>().unwrap_or(f64::NAN);
        minute = parts[1].parse::<f64>().unwrap_or(f64::NAN);
        if let Some(sec_part) = parts.get(2) {
            // Seconds may include a `.fraction` for ms.
            let (sec_body, frac) = match sec_part.split_once('.') {
                Some((s, f)) => (s, Some(f)),
                None => (*sec_part, None),
            };
            if iso_strict
                && (!is_fixed_digits(sec_body, 2)
                    || frac.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit())))
            {
                return f64::NAN;
            }
            second = sec_body.parse::<f64>().unwrap_or(f64::NAN);
            if let Some(f) = frac {
                let truncated: String = f.chars().take(3).collect();
                ms = format!("{:0<3}", truncated).parse::<f64>().unwrap_or(0.0);
            }
        }
        if let Some(offset_str) = offset {
            offset_minutes = match parse_offset(offset_str, iso_strict) {
                Some(m) => m,
                None => return f64::NAN,
            };
        }
    }
    let utc_ms = if rest.is_some() && offset_minutes == 0 && !has_explicit_zero_offset(rest) {
        super::make_local_date(zone, year, month - 1.0, day, hour, minute, second, ms)
    } else {
        make_date(year, month - 1.0, day, hour, minute, second, ms)
    };
    if !utc_ms.is_finite() {
        return f64::NAN;
    }
    utc_ms - (offset_minutes as f64) * 60_000.0
}

fn parse_legacy_date_string(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() == 6 && parts[0].ends_with(',') && parts[5] == "GMT" {
        let day = parts[1].parse::<f64>().ok()?;
        let month = super::month_abbreviation_index(parts[2])? as f64;
        let year = parts[3].parse::<f64>().ok()?;
        let (hour, minute, second) = parse_hms(parts[4])?;
        return Some(make_date(year, month, day, hour, minute, second, 0.0));
    }
    if parts.len() == 6 && parts[5].starts_with("GMT") {
        let month = super::month_abbreviation_index(parts[1])? as f64;
        let day = parts[2].parse::<f64>().ok()?;
        let year = parts[3].parse::<f64>().ok()?;
        let (hour, minute, second) = parse_hms(parts[4])?;
        let offset = parse_gmt_offset(parts[5])?;
        let utc = make_date(year, month, day, hour, minute, second, 0.0);
        if !utc.is_finite() {
            return Some(f64::NAN);
        }
        return Some(utc - offset as f64 * 60_000.0);
    }
    None
}

fn parse_hms(s: &str) -> Option<(f64, f64, f64)> {
    let mut fields = s.split(':');
    let hour = fields.next()?.parse::<f64>().ok()?;
    let minute = fields.next()?.parse::<f64>().ok()?;
    let second = fields.next()?.parse::<f64>().ok()?;
    if fields.next().is_some() {
        return None;
    }
    Some((hour, minute, second))
}

fn parse_gmt_offset(s: &str) -> Option<i64> {
    let body = s.strip_prefix("GMT")?;
    if body.is_empty() {
        return Some(0);
    }
    parse_offset(body, false)
}

fn split_at_first<'a>(s: &'a str, seps: &[char]) -> (&'a str, Option<&'a str>) {
    for (i, c) in s.char_indices() {
        if seps.contains(&c) {
            return (&s[..i], Some(&s[i + c.len_utf8()..]));
        }
    }
    (s, None)
}

fn split_offset(time: &str) -> (&str, Option<&str>) {
    if let Some(stripped) = time.strip_suffix('Z') {
        return (stripped, Some("Z"));
    }
    // Find a `+` / `-` after position 0 (not the leading sign).
    for (i, c) in time.char_indices().rev() {
        if c == '+' || c == '-' {
            if i == 0 {
                continue;
            }
            return (&time[..i], Some(&time[i..]));
        }
    }
    (time, None)
}

fn parse_offset(s: &str, iso_strict: bool) -> Option<i64> {
    if s == "Z" || s == "+00:00" || s == "-00:00" {
        return Some(0);
    }
    let (sign, body) = match s.chars().next()? {
        '+' => (1, &s[1..]),
        '-' => (-1, &s[1..]),
        _ => return None,
    };
    let (h, m) = match body.split_once(':') {
        Some((h, m)) => (h, m),
        // `±HHMM` and a bare `±HH` belong to the lenient reading only.
        None if iso_strict => return None,
        None if body.len() == 4 => (&body[..2], &body[2..]),
        None if body.len() == 2 => (body, "00"),
        _ => return None,
    };
    if iso_strict && (!is_fixed_digits(h, 2) || !is_fixed_digits(m, 2)) {
        return None;
    }
    let hours: i64 = h.parse().ok()?;
    let minutes: i64 = m.parse().ok()?;
    Some(sign * (hours * 60 + minutes))
}

/// `true` when `s` is exactly `width` ASCII digits.
fn is_fixed_digits(s: &str, width: usize) -> bool {
    s.len() == width && s.bytes().all(|b| b.is_ascii_digit())
}

fn has_explicit_zero_offset(rest: Option<&str>) -> bool {
    let Some(time) = rest else {
        return false;
    };
    time.ends_with('Z') || time.ends_with("+00:00") || time.ends_with("-00:00")
}

fn parse_date_components(input: &str, iso_strict: bool) -> Option<(f64, f64, f64)> {
    // `YYYY-MM-DD`, `YYYY-MM`, or `YYYY`.
    let (year_part, rest) = if input.starts_with(['+', '-']) {
        if input.len() < 7 {
            return None;
        }
        input.split_at(7)
    } else {
        match input.find('-') {
            Some(idx) => input.split_at(idx),
            None => (input, ""),
        }
    };
    if year_part == "-000000" {
        return None;
    }
    let year: f64 = year_part.parse().ok()?;
    let rest = rest.strip_prefix('-').unwrap_or(rest);
    let parts: Vec<&str> = rest.splitn(2, '-').collect();
    let month: f64 = parts
        .first()
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse().ok())
        .unwrap_or(1.0);
    let day: f64 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(1.0);
    if iso_strict {
        let year_digits = year_part.strip_prefix(['+', '-']).unwrap_or(year_part);
        let year_width = if year_part.len() == year_digits.len() {
            4
        } else {
            6
        };
        if !is_fixed_digits(year_digits, year_width) {
            return None;
        }
        for field in &parts {
            if !is_fixed_digits(field, 2) {
                return None;
            }
        }
    }
    Some((year, month, day))
}
