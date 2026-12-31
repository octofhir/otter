//! Parse BigInt digits from borrowed JS strings.
//!
//! # Contents
//! - Trim ECMAScript whitespace and select the radix before reading digits.
//!
//! # Invariants
//! - The parsed magnitude owns its digits before any GC allocation.
//!
//! # See also
//! - [super::ParsedInteger] and [crate::coerce].

use super::{DigitUnit, ParsedInteger};
use crate::number::parse::is_str_whitespace;
use crate::string::CodeUnits;

impl ParsedInteger {
    /// Parse while the source is borrowed. No heap references escape.
    pub(crate) fn from_string(
        string: crate::string::JsString,
        heap: &otter_gc::GcHeap,
    ) -> Option<Self> {
        string.with_code_units(heap, parse_string)
    }
}

/// §7.1.14.1 StringToBigInt. Trim at the source width before decoding ASCII
/// digits. Latin-1 NBSP is one code unit, not part of a UTF-8 sequence.
fn parse_string(units: CodeUnits<'_>) -> Option<ParsedInteger> {
    let whitespace = |unit: u16| char::from_u32(u32::from(unit)).is_some_and(is_str_whitespace);
    let mut start = 0;
    let mut end = units.len();
    while units.get(start).is_some_and(whitespace) {
        start += 1;
    }
    while end > start && units.get(end - 1).is_some_and(whitespace) {
        end -= 1;
    }
    if start == end {
        return Some(ParsedInteger::ZERO);
    }
    match units.slice(start..end) {
        CodeUnits::Latin1(bytes) => parse_trimmed(bytes),
        CodeUnits::Utf16(wide) => parse_trimmed(wide),
    }
}

fn parse_trimmed(units: &[impl DigitUnit]) -> Option<ParsedInteger> {
    if let [zero, prefix, body @ ..] = units
        && zero.digit_byte() == b'0'
    {
        let radix = match prefix.digit_byte() {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => return ParsedInteger::decimal(units),
        };
        return ParsedInteger::parse(body, radix, false);
    }
    ParsedInteger::decimal(units)
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigInt;

    fn parse(text: &str) -> Option<ParsedInteger> {
        parse_trimmed(text.as_bytes())
    }

    #[test]
    fn latin1_inputs_parse_before_the_result_allocation() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        heap.set_gc_stress(1, false);
        for (input, expected) in [
            (&b"\xa0\t-00042\xa0"[..], -42),
            (b"\x0b+9999999999999999999 ", 9_999_999_999_999_999_999i128),
            (b"18446744073709551616", 1i128 << 64),
            (b"\xa00XfF\r", 255),
            (b"\xa0 \t", 0),
            (b"-000", 0),
        ] {
            let s = crate::string::JsString::from_latin1(input, &mut heap).unwrap();
            let parsed = s.with_code_units(&heap, parse_string).unwrap();
            assert!(matches!(parsed, ParsedInteger::Scalar { .. }));
            let value = parsed.allocate(&mut heap).unwrap();
            assert_eq!(value.to_i128(&heap), Some(expected));
            assert_eq!(value.is_negative(&heap), expected < 0);
        }
    }

    #[test]
    fn parsed_integer_distinguishes_invalid_text_from_native_overflow() {
        for (text, expected) in [
            ("-170141183460469231731687303715884105728", Some(i128::MIN)),
            ("0x7fffffffffffffffffffffffffffffff", Some(i128::MAX)),
            ("0x80000000000000000000000000000000", None),
            ("-170141183460469231731687303715884105729", None),
            ("0x100000000000000000000000000000000", None),
        ] {
            assert_eq!(parse(text).unwrap().to_i128(), expected, "{text}");
        }
        assert!(parse("+0xf").is_none());
    }

    #[test]
    fn whitespace_and_nondigits_follow_ecmascript_code_units() {
        for input in [&b"1\xa02"[..], b"\x851", b"\xc2\xa01", b"\xb2", b"\x001"] {
            assert!(parse_string(CodeUnits::Latin1(input)).is_none());
        }
        let wide = [0xfeff, 0x2003, 0x2d, 0x37, 0x2029];
        assert!(matches!(
            parse_string(CodeUnits::Utf16(&wide)),
            Some(ParsedInteger::Scalar {
                negative: true,
                magnitude: 7
            })
        ));
        for nondigit in [0x0085, 0x0661, 0xff11, 0xd800, 0xdc00, 0x0131] {
            assert!(parse_string(CodeUnits::Utf16(&[nondigit, 0x32])).is_none());
        }
    }

    #[test]
    fn utf16_digits_parse_in_place_across_storage_boundaries() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        for (prefix, radix) in [("0B", 2), ("0o", 8), ("-", 10), ("0X", 16)] {
            for bits in [128usize, 129, 1200] {
                let n = (BigInt::from(1) << bits) - 1u8;
                let digits = n.to_str_radix(radix);
                let text = format!("\u{feff}{prefix}000{digits}\u{2029}");
                let mut wide: Vec<_> = text.encode_utf16().collect();
                let parsed = parse_string(CodeUnits::Utf16(&wide)).unwrap();
                let expected = if prefix == "-" { -n } else { n };
                assert_eq!(parsed.allocate(&mut heap).unwrap().to_num(&heap), expected);
                // A high byte must never be truncated to a valid ASCII digit.
                let last = wide.len() - 2;
                wide[last] |= 0x100;
                assert!(parse_string(CodeUnits::Utf16(&wide)).is_none());
            }
        }
    }

    #[test]
    fn radix_literals_only_accept_unsigned_prefixes() {
        for text in ["0xaF", "0XAf", "0o257", "0O257", "0b10101111", "0B10101111"] {
            assert!(matches!(
                parse(text),
                Some(ParsedInteger::Scalar {
                    negative: false,
                    magnitude: 175
                })
            ));
        }
        for text in [
            "0x",
            "-0o1",
            "+0b1",
            "0xπ",
            "0B2",
            "0x+1",
            "0o-1",
            "0b1_1",
            "0x0+1",
            "0o0-1",
            "0x000_1",
            "0x+fffffffffffffffffffffffffffffffff",
            "0x12345678901234567890123456789012_3",
        ] {
            assert!(parse(text).is_none(), "{text}");
        }
    }

    #[test]
    fn packed_radix_digits_cross_word_and_spill_boundaries() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        for (prefix, radix) in [("0B", 2), ("0o", 8), ("0X", 16)] {
            for bits in [
                129usize, 130, 131, 191, 192, 193, 1024, 1087, 1088, 1089, 4096,
            ] {
                let high = BigInt::from(1) << (bits - 1);
                for expected in [
                    &high * 2u8 - 1u8,
                    &high + (BigInt::from(1) << (bits / 2)) + 0xfeedu16,
                ] {
                    let digits = expected.to_str_radix(radix).to_ascii_uppercase();
                    let text = format!("{prefix}000{digits}");
                    let parsed = parse(&text).unwrap();
                    let result = parsed.allocate(&mut heap).unwrap();
                    assert_eq!(result.to_num(&heap), expected, "{bits} bits, radix {radix}");
                }
            }
            let digits = "1".repeat(1200);
            for invalid in ["+", "-", "_", "g", "é"] {
                assert!(parse(&format!("{prefix}000{invalid}{digits}")).is_none());
                assert!(parse(&format!("{prefix}{digits}{invalid}")).is_none());
            }
        }
    }

    #[test]
    fn radix_literals_choose_scalar_at_the_unsigned_boundary() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        for (prefix, radix) in [("0b", 2), ("0o", 8), ("0x", 16), ("", 10)] {
            for n in [0, 1, u128::MAX] {
                let digits = BigInt::from(n).to_str_radix(radix);
                let text = format!("{prefix}{}{digits}", "0".repeat(140));
                let parsed = parse(&text).unwrap();
                assert!(
                    matches!(parsed, ParsedInteger::Scalar { negative: false, magnitude } if magnitude == n)
                );
                assert_eq!(
                    parsed.allocate(&mut heap).unwrap().to_num(&heap),
                    BigInt::from(n)
                );
            }
            let wide = BigInt::from(1) << 128usize;
            let text = format!("{prefix}{}", wide.to_str_radix(radix));
            let parsed = parse(&text).unwrap();
            assert!(!matches!(parsed, ParsedInteger::Scalar { .. }));
            assert_eq!(parsed.allocate(&mut heap).unwrap().to_num(&heap), wide);
        }
    }
}
