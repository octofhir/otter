//! Date string parsing shared by Date.parse and single-argument construction.
//!
//! # Contents
//! - ISO date and time fields, legacy date strings and numeric zone offsets.
//!
//! # Invariants
//! - Input is already coerced. Invalid dates yield NaN.
//! - Date-only ISO input uses UTC. Local timestamps use the isolate's zone.
//!
//! # See also
//! - [super::make_date] and [super::make_local_date].

use super::make_date;

/// Parse an ISO 8601 / RFC 3339 date string per §21.4.1.18 — covers
/// the common `YYYY-MM-DDTHH:MM:SS[.sss][Z|±HH:MM]` shape and the
/// date-only form `YYYY-MM-DD`. Returns `NaN` for malformed input.
pub(crate) fn parse_date(zone: &mut crate::date::LocalTimeZone, input: &str) -> f64 {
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
