//! JavaScript literal text in parser and bytecode coordinates.
//!
//! # Contents
//! - Strings, directives and templates share one cooked-unit stream.
//! - RegExp patterns and raw template parts retain source spelling.
//!
//! # Invariants
//! - Only input originating in a JS string uses the WTF-16 transport.
//! - OXC owns JS escape interpretation. The raw AST token distinguishes
//!   a copied transport marker from a marker produced by a Unicode escape.
//! - Interning, constant folding, verification and caching see final values.
//!
//! # See also
//! - [otter_bytecode::wtf16] defines the shared spelling.
//! - [crate::module_state] owns constant identity and name promotion.

use crate::ModuleBuilder;
use otter_bytecode::wtf16::{self, MARKER, MARKER_CHAR};
use oxc_ast::ast::StringLiteral;
use oxc_str::JSStr;

impl ModuleBuilder<'_> {
    pub(crate) fn intern_string_literal(&mut self, literal: &StringLiteral<'_>) -> u32 {
        self.intern_cooked(literal.value, token(literal))
    }

    pub(crate) fn intern_cooked(&mut self, text: JSStr<'_>, raw: &str) -> u32 {
        if !self.escaped
            && let Some(text) = text.as_str()
        {
            return self.intern_units(text.encode_utf16(), false);
        }
        self.intern_units(cooked_units(text, raw, self.escaped), false)
    }

    pub(crate) fn string_units_for(&self, literal: &StringLiteral<'_>) -> Vec<u16> {
        cooked_units(literal.value, token(literal), self.escaped).collect()
    }

    pub(crate) fn raw_units(&self, raw: &str) -> Vec<u16> {
        if self.escaped {
            wtf16::units(raw).collect()
        } else {
            raw.encode_utf16().collect()
        }
    }

    /// A name site needs an exact UTF-8 spelling. A source marker might
    /// denote a lone surrogate, so let ordinary literal lowering handle it.
    pub(crate) fn literal_name<'a>(&self, literal: &'a StringLiteral<'_>) -> Option<&'a str> {
        let text = literal.value.as_str()?;
        (!self.escaped || !wtf16::is_escaped(token(literal))).then_some(text)
    }
}

fn token<'a>(literal: &'a StringLiteral<'_>) -> &'a str {
    literal.raw.as_ref().map_or("", |raw| raw.as_str())
}

pub(crate) fn cooked_units<'a>(
    text: JSStr<'a>,
    raw: &'a str,
    escaped: bool,
) -> impl Iterator<Item = u16> + 'a {
    let mut units = text.encode_utf16().peekable();
    let mut source = raw.chars();
    std::iter::from_fn(move || {
        let unit = units.next()?;
        if escaped
            && unit == MARKER
            && copied_marker(&mut source)
            && let Some(decoded) = units.peek().copied().and_then(wtf16::decode_pair)
        {
            units.next();
            return Some(decoded);
        }
        Some(unit)
    })
}

/// Visit only marker origins, in order. This cursor advances only when the
/// cooked value contains a marker. Other escapes, including line continuations
/// and astral code points, need no offset calculation or second decoding.
fn copied_marker(raw: &mut std::str::Chars<'_>) -> bool {
    while let Some(ch) = raw.next() {
        let ch = if ch == '\\' {
            let Some(next) = raw.next() else { break };
            if next == 'u' {
                let tail = raw.as_str();
                let digits = if let Some(rest) = tail.strip_prefix('{') {
                    rest.split_once('}').map(|(hex, _)| hex)
                } else {
                    tail.get(..4)
                };
                if digits.and_then(|hex| u16::from_str_radix(hex, 16).ok()) == Some(MARKER) {
                    return false;
                }
            }
            next
        } else {
            ch
        };
        if ch == MARKER_CHAR {
            raw.next();
            return true;
        }
    }
    false
}
