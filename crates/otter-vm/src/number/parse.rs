//! Foundation `Number` parsing + predicates.
//!
//! Houses every spec algorithm that turns a string / Value into a
//! `NumberValue` or asks a yes/no question about a numeric value.
//! Both the global functions (`parseInt` / `parseFloat` / `isNaN` /
//! `isFinite`) and their `Number.<name>` static aliases reach for
//! this module — there is exactly one implementation of each.
//!
//! # Contents
//! - [`to_number_from_string`] — §7.1.4 string → Number coercion.
//! - [`to_number_from_js_string`] — the same over a heap string, parsing an
//!   all-ASCII Latin-1 body without a copy.
//! - [convert_non_number] resolves non-throwing scalar conversions in dispatch.
//! - [`to_number_value`] — §7.1.4 Value → Number coercion (used by
//!   global `isNaN` / `isFinite` after their ToNumber step).
//! - [`parse_int`] — §19.2.5 ParseInt(string, radix).
//! - [`parse_int_string_exact`] — parse the integer prefix without staging
//!   bytes or code units, with a direct Latin-1 decimal scan.
//! - [`parse_float`] — §19.2.4 ParseFloat(string).
//! - [`is_nan`] — §21.1.2.3 `Number.isNaN` (strict, no coercion).
//! - [`is_finite`] — §21.1.2.2 `Number.isFinite`.
//! - [`is_integer`] — §21.1.2.5 `Number.isInteger`.
//! - [`is_safe_integer`] — §21.1.2.6 `Number.isSafeInteger`.
//!
//! # Invariants
//! [convert_non_number] distinguishes an actual NaN result from inputs that
//! require a conversion driver or an exception.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-tonumber>
//! - <https://tc39.es/ecma262/#sec-parseint-string-radix>
//! - <https://tc39.es/ecma262/#sec-parsefloat-string>

use super::NumberValue;
use crate::Value;

/// Spec `StrWhiteSpace` = `WhiteSpace` ∪ `LineTerminator` (§7.1.4.1).
///
/// This is the set `ToNumber(string)`, `parseInt`, and `parseFloat`
/// trim. It differs from Rust's [`char::is_whitespace`] in two code
/// points: U+FEFF (ZWNBSP) counts as whitespace here but not in Rust,
/// and U+0085 (NEL) counts in Rust but is not `StrWhiteSpace`. The set
/// mirrors `is_ws_code_unit` in `string::prototype`.
pub(crate) fn is_str_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// Foundation subset of `ToNumber(string)`.
///
/// Accepts:
/// - empty / whitespace-only strings → `+0`;
/// - `"Infinity"`, `"+Infinity"`, `"-Infinity"`;
/// - `"NaN"`;
/// - decimal-integer / decimal-float text (Rust `f64::from_str`).
///
/// Per §7.1.4.1 `StringToNumber`. Recognises decimal, hex (`0x` /
/// `0X`), binary (`0b` / `0B`), and octal (`0o` / `0O`) prefixed
/// integer literals as well as the decimal floating-point grammar
/// (`+/-`, integer/fraction/exponent). Unparseable strings → `NaN`.
#[must_use]
pub fn to_number_from_string(text: &str) -> NumberValue {
    if let Some(number) = short_decimal_integer(text.as_bytes()) {
        return number;
    }
    let trimmed = text.trim_matches(is_str_whitespace);
    if trimmed.is_empty() {
        return NumberValue::Smi(0);
    }
    match trimmed {
        "NaN" => return NumberValue::Double(f64::NAN),
        "Infinity" | "+Infinity" => return NumberValue::Double(f64::INFINITY),
        "-Infinity" => return NumberValue::Double(f64::NEG_INFINITY),
        _ => {}
    }
    // §7.1.4.1.3 NonDecimalIntegerLiteral. Spec disallows a sign
    // prefix on hex / binary / octal forms (so `"-0x10"` → NaN).
    if let Some(rest) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return parse_radix_digits(rest, 16);
    }
    if let Some(rest) = trimmed
        .strip_prefix("0b")
        .or_else(|| trimmed.strip_prefix("0B"))
    {
        return parse_radix_digits(rest, 2);
    }
    if let Some(rest) = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
    {
        return parse_radix_digits(rest, 8);
    }
    // §7.1.4.1.3 — the StringNumericLiteral grammar accepts only the
    // exact tokens `Infinity` / `+Infinity` / `-Infinity` (matched
    // above) and the DecimalNumericLiteral form below. Rust's
    // `f64::parse` is case-insensitive and also accepts `inf` / `nan`,
    // so reject any case-folded "infinity" / "inf" / "nan" variant
    // that did not already match the spec-exact constants.
    let stripped = trimmed
        .strip_prefix('+')
        .or_else(|| trimmed.strip_prefix('-'))
        .unwrap_or(trimmed);
    if ["infinity", "inf", "nan"]
        .iter()
        .any(|word| stripped.eq_ignore_ascii_case(word))
    {
        return NumberValue::Double(f64::NAN);
    }
    match trimmed.parse::<f64>() {
        Ok(d) => NumberValue::Double(d).canonicalize(),
        Err(_) => NumberValue::Double(f64::NAN),
    }
}

/// At most nine decimal digits always fit in the narrow representation.
/// Handle the sign here so the generic float parser only sees wider or more
/// complex input and negative zero retains its observable sign.
fn short_decimal_integer(bytes: &[u8]) -> Option<NumberValue> {
    let (negative, digits) = match bytes {
        [b'-', digits @ ..] => (true, digits),
        [b'+', digits @ ..] => (false, digits),
        _ => (false, bytes),
    };
    if digits.is_empty() || digits.len() > 9 {
        return None;
    }
    let mut number = 0i32;
    for &byte in digits {
        let digit = byte.wrapping_sub(b'0');
        if digit > 9 {
            return None;
        }
        number = number * 10 + i32::from(digit);
    }
    Some(if negative && number == 0 {
        NumberValue::Double(-0.0)
    } else {
        NumberValue::Smi(if negative { -number } else { number })
    })
}

/// §7.1.4 ToNumber over a JavaScript string. An all-ASCII Latin-1 body is
/// parsed in place; any other body is widened once for the general parser.
#[must_use]
pub fn to_number_from_js_string(string: crate::JsString, heap: &otter_gc::GcHeap) -> NumberValue {
    string
        .with_latin1(heap, |bytes| {
            // Every StringNumericLiteral character outside StrWhiteSpace is
            // ASCII; a non-ASCII Latin-1 byte (such as NBSP) takes the
            // general path.
            bytes.is_ascii().then(|| {
                // SAFETY: ASCII bytes are valid UTF-8.
                to_number_from_string(unsafe { std::str::from_utf8_unchecked(bytes) })
            })
        })
        .flatten()
        .unwrap_or_else(|| to_number_from_string(&string.to_lossy_string(heap)))
}

fn parse_radix_digits(digits: &str, radix: u32) -> NumberValue {
    if digits.is_empty() {
        return NumberValue::Double(f64::NAN);
    }
    let mut value: f64 = 0.0;
    for ch in digits.chars() {
        let Some(d) = ch.to_digit(radix) else {
            return NumberValue::Double(f64::NAN);
        };
        value = value * f64::from(radix) + f64::from(d);
    }
    NumberValue::Double(value).canonicalize()
}

/// §7.1.4 ToNumber for an arbitrary `Value` — returns the raw
/// `f64` so callers can feed it into `isNaN` / `isFinite` /
/// numeric comparisons without going through the `NumberValue`
/// canonicalisation. The implementation lives here so the global
/// functions and the Number-namespace statics share it.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-tonumber>
#[must_use]
pub fn to_number_value(value: &Value, heap: &otter_gc::GcHeap) -> f64 {
    value
        .as_number()
        .or_else(|| convert_non_number(*value, heap))
        .map_or(f64::NAN, NumberValue::as_f64)
}

/// Both callers have handled Numbers. Keep BigInt, Symbol and objects
/// out of this conversion so dispatch can preserve observable behavior.
#[inline]
pub(crate) fn convert_non_number(value: Value, heap: &otter_gc::GcHeap) -> Option<NumberValue> {
    if let Some(b) = value.as_boolean() {
        Some(NumberValue::Smi(i32::from(b)))
    } else if value.is_null() {
        Some(NumberValue::Smi(0))
    } else if value.is_undefined() {
        Some(NumberValue::Double(f64::NAN))
    } else {
        value
            .as_string(heap)
            .map(|s| to_number_from_js_string(s, heap))
    }
}

/// §7.1.5 `ToIntegerOrInfinity(value)`. Coerces via [`to_number_value`]
/// then truncates toward zero; `NaN` collapses to `0`, infinities
/// pass through unchanged. Used by `Number.prototype.{toFixed,
/// toExponential, toPrecision}` for their fractional-digit /
/// precision arguments.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-tointegerorinfinity>
#[must_use]
pub fn to_integer_or_infinity(value: &Value, heap: &otter_gc::GcHeap) -> f64 {
    let n = to_number_value(value, heap);
    if n.is_nan() {
        0.0
    } else if !n.is_finite() {
        n
    } else {
        n.trunc()
    }
}

/// Outcome of a strict `ToIntegerOrInfinity` coercion: distinguishes
/// the `Symbol` / `BigInt` arms (which spec-mandate a `TypeError`)
/// from the rest.
#[derive(Debug, Clone, Copy)]
pub enum IntegerCoercion {
    /// Successful coercion. Carries the truncated `f64`.
    Ok(f64),
    /// `Symbol` argument; `ToNumber(Symbol)` throws `TypeError`.
    SymbolNotConvertible,
    /// `BigInt` argument; `ToNumber(BigInt)` throws `TypeError`.
    BigIntNotConvertible,
}

/// Strict version of [`to_integer_or_infinity`] that surfaces the
/// `Symbol` / `BigInt` arms separately so the caller can throw a
/// spec-correct `TypeError` (per §7.1.4 ToNumber). Other inputs go
/// through [`to_number_value`] like the loose form.
#[must_use]
pub fn to_integer_or_infinity_strict(value: &Value, heap: &otter_gc::GcHeap) -> IntegerCoercion {
    if value.is_symbol() {
        IntegerCoercion::SymbolNotConvertible
    } else if value.is_big_int() {
        IntegerCoercion::BigIntNotConvertible
    } else {
        IntegerCoercion::Ok(to_integer_or_infinity(value, heap))
    }
}

/// §19.2.5 ParseInt(string, radix). Strips whitespace + optional
/// sign, autodetects `0x` / `0X` when radix is 0 or 16, then walks
/// digits in `radix` (default 10). Returns `NaN` when no digit
/// parses.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-parseint-string-radix>
#[must_use]
pub fn parse_int(input: &str, radix: i32) -> NumberValue {
    if let Some(integer) = parse_int_exact(input.chars(), radix) {
        return integer;
    }
    let (negative, radix, chars) = parse_int_prefix(input.chars(), radix);
    let chars = chars.take_while(|c| c.is_digit(radix));
    let n = if radix == 10 {
        // Only an overflowing decimal run needs a buffer for correctly
        // rounded binary64 conversion. Skip leading zeros in that buffer.
        chars
            .skip_while(|&c| c == '0')
            .collect::<String>()
            .parse::<f64>()
            .unwrap_or(f64::NAN)
    } else {
        chars.fold(0.0, |acc, c| {
            acc * f64::from(radix) + f64::from(c.to_digit(radix).expect("checked digit"))
        })
    };
    NumberValue::from_f64(if negative { -n } else { n })
}

/// Parse a JS string with no allocation when the magnitude fits signed
/// 64-bit. A rope is traversed only as far as the first nondigit.
pub(crate) fn parse_int_string_exact(
    string: crate::JsString,
    heap: &otter_gc::GcHeap,
    radix: i32,
) -> Option<NumberValue> {
    if let Some(result) = string.with_latin1(heap, |bytes| {
        if radix == 10 {
            return parse_decimal_prefix_latin1(bytes);
        }
        parse_int_exact(bytes.iter().copied().map(char::from), radix)
    }) {
        return result;
    }
    parse_int_exact(
        string.code_units(heap).map(|unit| {
            // A surrogate always ends the ASCII digit run and is never
            // ECMAScript whitespace.
            char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER)
        }),
        radix,
    )
}

/// The Latin-1 subset of ECMAScript whitespace followed by the first
/// decimal digit run. Longer magnitudes retain the full parser's rounding.
fn parse_decimal_prefix_latin1(bytes: &[u8]) -> Option<NumberValue> {
    let Some(first) = bytes
        .iter()
        .position(|&byte| !matches!(byte, b'\t'..=b'\r' | b' ' | 0xa0))
    else {
        return Some(NumberValue::Double(f64::NAN));
    };
    let (negative, digits) = match &bytes[first..] {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        digits => (false, digits),
    };
    let mut digits = digits.iter().map_while(|&byte| {
        let digit = byte.wrapping_sub(b'0');
        (digit <= 9).then_some(i64::from(digit))
    });
    let Some(mut value) = digits.next() else {
        return Some(NumberValue::Double(f64::NAN));
    };
    for digit in digits {
        value = value.checked_mul(10)?.checked_add(digit)?;
    }
    let number = value as f64;
    Some(NumberValue::from_f64(if negative {
        -number
    } else {
        number
    }))
}

/// The numeric part of ParseInt after coercion. Invalid spellings are a
/// completed NaN. Only overflow requires the general rounding path.
fn parse_int_exact(chars: impl Iterator<Item = char>, radix: i32) -> Option<NumberValue> {
    let (negative, radix, mut digits) = parse_int_prefix(chars, radix);
    if !(2..=36).contains(&radix) {
        return Some(NumberValue::Double(f64::NAN));
    }
    let Some(first) = digits.next().and_then(|c| c.to_digit(radix)) else {
        return Some(NumberValue::Double(f64::NAN));
    };
    let mut value = i64::from(first);
    for digit in digits.map_while(|c| c.to_digit(radix)) {
        value = value
            .checked_mul(i64::from(radix))?
            .checked_add(i64::from(digit))?;
    }
    let value = value as f64;
    Some(NumberValue::from_f64(if negative { -value } else { value }))
}

fn parse_int_prefix(
    chars: impl Iterator<Item = char>,
    radix: i32,
) -> (bool, u32, impl Iterator<Item = char>) {
    let mut chars = chars.skip_while(|&c| is_str_whitespace(c)).peekable();
    let negative = matches!(chars.peek(), Some('-'));
    if matches!(chars.peek(), Some('+' | '-')) {
        chars.next();
    }
    let mut first = None;
    let mut radix = radix;
    if (radix == 0 || radix == 16) && chars.peek() == Some(&'0') {
        let zero = chars.next();
        if matches!(chars.peek(), Some('x' | 'X')) {
            chars.next();
            radix = 16;
        } else {
            first = zero;
        }
    }
    if radix == 0 {
        radix = 10;
    }
    (negative, radix as u32, first.into_iter().chain(chars))
}

/// §19.2.4 ParseFloat(string).
#[must_use]
pub fn parse_float(input: &str) -> NumberValue {
    let s = input.trim_start_matches(is_str_whitespace);
    if s.starts_with("Infinity") || s.starts_with("+Infinity") {
        return NumberValue::Double(f64::INFINITY);
    }
    if s.starts_with("-Infinity") {
        return NumberValue::Double(f64::NEG_INFINITY);
    }
    // `end` tracks how far the greedy scan has advanced; `last_valid`
    // tracks the end of the longest prefix that is itself a complete
    // StrDecimalLiteral. A dangling `e`, `e-`, or trailing sign advances
    // `end` but not `last_valid`, so `parseFloat("1ex")` keeps the `"1"`
    // prefix instead of failing on `"1e"`.
    let mut end = 0usize;
    let mut last_valid = 0usize;
    let mut seen_digit = false;
    let mut seen_dot = false;
    let mut seen_exp = false;
    let mut seen_exp_digit = false;
    for (i, c) in s.char_indices() {
        match c {
            '+' | '-' if i == end => {
                end = i + c.len_utf8();
            }
            '0'..='9' => {
                end = i + c.len_utf8();
                if seen_exp {
                    seen_exp_digit = true;
                } else {
                    seen_digit = true;
                }
                last_valid = end;
            }
            '.' if !seen_dot && !seen_exp => {
                seen_dot = true;
                end = i + c.len_utf8();
                // `"1."` is a complete literal; `".` alone (no integer
                // part yet) only becomes valid once a fraction digit
                // follows.
                if seen_digit {
                    last_valid = end;
                }
            }
            'e' | 'E' if seen_digit && !seen_exp => {
                seen_exp = true;
                end = i + c.len_utf8();
            }
            '+' | '-' if seen_exp && !seen_exp_digit && s[..i].ends_with(['e', 'E']) => {
                end = i + c.len_utf8();
            }
            _ => break,
        }
    }
    if !seen_digit {
        return NumberValue::Double(f64::NAN);
    }
    match s[..last_valid].parse::<f64>() {
        Ok(v) => NumberValue::from_f64(v),
        Err(_) => NumberValue::Double(f64::NAN),
    }
}

/// §21.1.2.3 `Number.isNaN(n)` — strict, no coercion. Pair with
/// [`to_number_value`] for the global `isNaN` semantics.
#[must_use]
pub fn is_nan(n: f64) -> bool {
    n.is_nan()
}

/// §21.1.2.2 `Number.isFinite(n)` — strict, no coercion.
#[must_use]
pub fn is_finite(n: f64) -> bool {
    n.is_finite()
}

/// §21.1.2.5 `Number.isInteger(value)`.
#[must_use]
pub fn is_integer(value: &Value) -> bool {
    if let Some(n) = value.as_number() {
        let v = n.as_f64();
        v.is_finite() && v.trunc() == v
    } else {
        false
    }
}

/// §21.1.2.6 `Number.isSafeInteger(value)`.
#[must_use]
pub fn is_safe_integer(value: &Value) -> bool {
    if let Some(n) = value.as_number() {
        let v = n.as_f64();
        v.is_finite() && v.trunc() == v && v.abs() <= 9_007_199_254_740_991.0
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subset_round_trip() {
        assert_eq!(to_number_from_string("42"), NumberValue::Smi(42));
        assert_eq!(to_number_from_string("  17 "), NumberValue::Smi(17));
        assert!(to_number_from_string("NaN").is_nan());
        assert!(to_number_from_string("Infinity").is_infinite());
        assert!(to_number_from_string("-Infinity").is_infinite());
        assert_eq!(to_number_from_string(""), NumberValue::Smi(0));
        assert!(to_number_from_string("foo").is_nan());
        match to_number_from_string("1.5") {
            NumberValue::Double(d) => assert!((d - 1.5).abs() < 1e-12),
            other => panic!("expected Double, got {other:?}"),
        }
    }

    #[test]
    fn heap_string_parse_matches_the_text_parser_for_every_body() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let latin1_nbsp = "\u{a0}12\u{a0}";
        let utf16 = "\u{2003}0x1F\u{2003}";
        for text in [
            "42",
            " 17 ",
            "1.5",
            "-0",
            "0x1F",
            "0b101",
            "1e3",
            "",
            "Infinity",
            "-Infinity",
            "infinity",
            "INF",
            "+nan",
            "NaN",
            "foo",
            "1_000",
            latin1_nbsp,
            utf16,
        ] {
            let string = crate::JsString::from_str(text, &mut heap).expect("heap string");
            let parsed = to_number_from_js_string(string, &heap);
            let expected = to_number_from_string(text);
            assert_eq!(
                parsed.as_f64().to_bits(),
                expected.as_f64().to_bits(),
                "{text:?}"
            );
        }
        let nbsp = crate::JsString::from_str(latin1_nbsp, &mut heap).expect("heap string");
        assert_eq!(to_number_from_js_string(nbsp, &heap), NumberValue::Smi(12));
        let wide = crate::JsString::from_str(utf16, &mut heap).expect("heap string");
        assert_eq!(to_number_from_js_string(wide, &heap), NumberValue::Smi(31));
    }
}
