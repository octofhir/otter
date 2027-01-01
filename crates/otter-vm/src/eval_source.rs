//! Lossless transport of a WTF-16 source string through a UTF-8 parser.
//!
//! `eval`, indirect `eval`, and the `Function` constructor take their source
//! from a JS string, which is WTF-16 and may hold an unpaired surrogate. The
//! parser takes `&str`, which cannot: converting lossily turns every unpaired
//! surrogate into U+FFFD, so `eval("/" + "\\" + String.fromCharCode(0xD800) +
//! "/").source` came back with the wrong code unit — and so did every string
//! and template literal spelled with a raw surrogate.
//!
//! The escape below carries those code units through the parser and restores
//! them in the compiled module. Literal text is the only place an unpaired
//! surrogate can legally appear (it is not an identifier character), and every
//! literal reaches the runtime as WTF-16 data, so the two ends of the
//! escape are [`encode_string`] over the source and [`decode_module`] over the
//! constants and template sites.
//!
//! # Contents
//! - [`encode_string`] — JS string source to parser-ready UTF-8.
//! - [`decode_module`] — restore the escaped code units in a compiled module.
//!
//! # Invariants
//! - The escape is [`crate::wtf16_escape`]'s: self-delimiting, so every
//!   marker in the encoded text introduces exactly one escape.
//! - Encoding is unconditional, so sources assembled from several encoded
//!   pieces (the `Function` constructor's parameters and body) decode as one.
//! - A well-formed surrogate pair is left alone; only unpaired halves escape.
//!
//! # See also
//! - `eval_ops` links the source. `lazy_compile` restores first-call literals.
//! - `function_metadata` decodes only the requested function range.

use crate::wtf16_escape::{MARKER, decode_units};
use otter_bytecode::{BytecodeModule, Constant, TemplatePart};

/// Encode a WTF-16 source string as UTF-8 the parser can accept.
#[must_use]
pub(crate) fn encode_string(string: crate::JsString, heap: &otter_gc::GcHeap) -> String {
    string.to_key_spelling(heap)
}

/// Restore escaped code units in every literal a compiled module carries.
pub(crate) fn decode_module(module: &mut BytecodeModule) {
    for constant in &mut module.constants {
        match constant {
            Constant::String { utf16 } | Constant::StringLiteral { utf16 } => {
                let len = decode_units(utf16);
                utf16.truncate(len);
            }
            Constant::RegExp { pattern_utf16, .. } => {
                let len = decode_units(pattern_utf16);
                pattern_utf16.truncate(len);
            }
            Constant::ArrayBoilerplate { elements } => {
                for element in elements {
                    if let otter_bytecode::BoilerplateElement::String { utf16 } = element {
                        let len = decode_units(utf16);
                        utf16.truncate(len);
                    }
                }
            }
            Constant::Number { .. } | Constant::FunctionId { .. } | Constant::BigInt { .. } => {}
        }
    }
    for part in module.template_sites.iter_mut().flatten() {
        let raw = match part {
            TemplatePart::Verbatim(units) | TemplatePart::Invalid(units) => units,
            TemplatePart::Escaped { raw, cooked } => {
                restore_template_cooked(raw, cooked);
                raw
            }
        };
        let len = decode_units(raw);
        raw.truncate(len);
    }
    // Keep the original spelling. All byte spans index the parser input.
}

/// In an OXC-validated quasi, a Unicode escape can *produce* the marker
/// without it occurring in the input. Only collapse pairs copied from the
/// source. Escape widths map raw offsets to cooked offsets, leaving all
/// interpretation of the JavaScript escapes to the parser.
fn restore_template_cooked(raw: &[u16], cooked: &mut Vec<u16>) {
    let Some(last) = raw.iter().rposition(|&unit| unit == MARKER) else {
        return;
    };
    let (mut source, mut read, mut write) = (0, 0, 0);
    while source <= last {
        if raw[source] == MARKER {
            let Some(pair) = cooked.get_mut(read..read + 2) else {
                return;
            };
            if pair.first() != Some(&MARKER) || decode_units(pair) != 1 {
                return;
            }
            cooked[write] = cooked[read];
            source += 2;
            read += 2;
            write += 1;
            continue;
        }
        let mut width = 1;
        if raw[source] == u16::from(b'\\') {
            source += 1;
            match raw[source] {
                // A non-escape character following a slash is copied.
                MARKER => continue,
                0x0a | 0x0d | 0x2028 | 0x2029 => width = 0,
                c if c == u16::from(b'x') => source += 2,
                c if c == u16::from(b'u') => {
                    if raw.get(source + 1) == Some(&u16::from(b'{')) {
                        let digits = &raw[source + 2..];
                        let Some(end) = digits.iter().position(|&c| c == u16::from(b'}')) else {
                            return;
                        };
                        if digits[..end]
                            .iter()
                            .skip_while(|&&c| c == u16::from(b'0'))
                            .count()
                            > 4
                        {
                            width = 2;
                        }
                        source += end + 2;
                    } else {
                        source += 4;
                    }
                }
                _ => {}
            }
        }
        source += 1;
        if read + width > cooked.len() {
            return;
        }
        if write != read {
            cooked.copy_within(read..read + width, write);
        }
        write += width;
        read += width;
    }
    cooked.copy_within(read.., write);
    cooked.truncate(cooked.len() - (read - write));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wtf16_escape;

    fn round_trip(units: &[u16]) -> Vec<u16> {
        let encoded = wtf16_escape::encode(units);
        let mut decoded: Vec<u16> = encoded.encode_utf16().collect();
        let len = decode_units(&mut decoded);
        decoded.truncate(len);
        decoded
    }

    #[test]
    fn unpaired_surrogates_survive_the_parser_encoding() {
        for unit in [0xD800u16, 0xDBFF, 0xDC00, 0xDFFF] {
            let source = ['/' as u16, '\\' as u16, unit, '/' as u16];
            assert!(!wtf16_escape::encode(&source).contains('\u{FFFD}'));
            assert_eq!(round_trip(&source), source);
        }
    }

    #[test]
    fn cooked_unicode_escapes_do_not_introduce_source_markers() {
        let mut raw: Vec<u16> = r"\uE000\uE001".encode_utf16().collect();
        raw.extend([0xe000, 0xe001]);
        let mut cooked = vec![0xe000, 0xe001, 0xe000, 0xe001];
        restore_template_cooked(&raw, &mut cooked);
        assert_eq!(cooked, [0xe000, 0xe001, 0xd800]);
    }

    #[test]
    fn marker_and_pairs_are_left_as_the_author_wrote_them() {
        // A literal marker in a source that also needs escaping.
        let source: Vec<u16> = "a\u{E000}b".encode_utf16().chain([0xD800]).collect();
        assert_eq!(round_trip(&source), source);
        // A well-formed pair is not an escape, and a source without either is
        // handed to the parser untouched.
        let pair: Vec<u16> = "x\u{1F600}y".encode_utf16().collect();
        assert_eq!(wtf16_escape::encode(&pair), "x\u{1F600}y");
        assert_eq!(round_trip(&pair), pair);
    }
}
