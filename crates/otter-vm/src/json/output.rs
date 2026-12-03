//! Write JSON in JavaScript string code units.
//!
//! # Contents
//! - [`JsonOutput`] accumulates Latin-1 bytes or UTF-16 units and publishes the result.
//! - [`quote_key`] and [`quote_units`] also write cached UTF-8 keys and heap-only JSON.
//!
//! # Invariants
//! - Positions count UTF-16 code units in either storage width, including after widening.
//! - Lone surrogates in quoted values are escaped. Valid pairs are copied verbatim.
//!
//! # See also
//! - [`super::serialize`] owns observable serialization and rollback.

use crate::string::{CodeUnits, JsString};
use otter_gc::{GcHeap, OutOfMemory};

pub(super) enum JsonOutput {
    Latin1(Vec<u8>),
    Wide(Vec<u16>),
}

impl JsonOutput {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self::Latin1(Vec::with_capacity(capacity))
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Latin1(bytes) => bytes.len(),
            Self::Wide(units) => units.len(),
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        match self {
            Self::Latin1(bytes) => bytes.capacity(),
            Self::Wide(units) => units.capacity() * size_of::<u16>(),
        }
    }

    pub(super) fn truncate(&mut self, position: usize) {
        match self {
            Self::Latin1(bytes) => bytes.truncate(position),
            Self::Wide(units) => units.truncate(position),
        }
    }

    pub(super) fn push_ascii(&mut self, byte: u8) {
        debug_assert!(byte.is_ascii());
        match self {
            Self::Latin1(bytes) => bytes.push(byte),
            Self::Wide(units) => units.push(u16::from(byte)),
        }
    }

    pub(super) fn latin1(&mut self, span: &[u8]) {
        match self {
            Self::Latin1(bytes) => bytes.extend_from_slice(span),
            Self::Wide(units) => units.extend(span.iter().copied().map(u16::from)),
        }
    }

    fn widen(&mut self, extra: usize) -> &mut Vec<u16> {
        if let Self::Latin1(bytes) = self {
            let mut units = Vec::with_capacity(bytes.capacity().max(bytes.len() + extra));
            units.extend(bytes.iter().copied().map(u16::from));
            *self = Self::Wide(units);
        }
        let Self::Wide(units) = self else {
            unreachable!()
        };
        units
    }

    pub(super) fn append(&mut self, other: &Self) {
        match other {
            Self::Latin1(bytes) => self.latin1(bytes),
            Self::Wide(units) => self.push_units(units),
        }
    }

    pub(super) fn push_string(&mut self, string: JsString, heap: &GcHeap) {
        string.with_code_units(heap, |units| match units {
            CodeUnits::Latin1(bytes) => self.latin1(bytes),
            CodeUnits::Utf16(wide) => self.push_units(wide),
        });
    }

    pub(super) fn quoted(&mut self, string: JsString, heap: &GcHeap) {
        string.with_code_units(heap, |units| match units {
            CodeUnits::Latin1(bytes) => {
                match self {
                    Self::Latin1(out) => out.reserve(bytes.len() + 2),
                    Self::Wide(out) => out.reserve(bytes.len() + 2),
                }
                self.push_ascii(b'"');
                let mut start = 0;
                while start < bytes.len() {
                    let end = super::scan::find_first_escape(bytes, start);
                    self.latin1(&bytes[start..end]);
                    if end == bytes.len() {
                        break;
                    }
                    escape(u16::from(bytes[end]), self);
                    start = end + 1;
                }
                self.push_ascii(b'"');
            }
            CodeUnits::Utf16(units) => quote_units(units, self),
        });
    }

    pub(super) fn finish(self, heap: &mut GcHeap) -> Result<JsString, OutOfMemory> {
        match self {
            Self::Latin1(bytes) => JsString::from_latin1(&bytes, heap),
            Self::Wide(units) => JsString::from_utf16_units(&units, heap),
        }
    }
}

/// Separate storage from the single set of well-formed JSON quoting rules.
pub(super) trait TextSink {
    fn push_str(&mut self, text: &str);
    fn push_units(&mut self, span: &[u16]);
}

impl TextSink for JsonOutput {
    fn push_str(&mut self, text: &str) {
        if text.is_ascii() {
            self.latin1(text.as_bytes());
        } else if matches!(self, Self::Latin1(_)) && text.bytes().all(|b| b < 0xc4) {
            let Self::Latin1(bytes) = self else {
                unreachable!()
            };
            bytes.extend(text.chars().map(|ch| ch as u8));
        } else {
            self.widen(text.len()).extend(text.encode_utf16());
        }
    }

    fn push_units(&mut self, span: &[u16]) {
        if let Self::Latin1(bytes) = self
            && span.iter().all(|&unit| unit <= 255)
        {
            bytes.extend(span.iter().map(|&unit| unit as u8));
            return;
        }
        self.widen(span.len()).extend_from_slice(span);
    }
}

impl TextSink for String {
    fn push_str(&mut self, text: &str) {
        String::push_str(self, text);
    }
    fn push_units(&mut self, span: &[u16]) {
        self.extend(
            char::decode_utf16(span.iter().copied())
                .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)),
        );
    }
}

fn escape(unit: u16, out: &mut impl TextSink) {
    let short = match unit {
        0x22 => "\\\"",
        0x5c => "\\\\",
        0x08 => "\\b",
        0x0c => "\\f",
        0x0a => "\\n",
        0x0d => "\\r",
        0x09 => "\\t",
        _ => {
            let hex = b"0123456789abcdef";
            let repr = [
                b'\\',
                b'u',
                hex[(unit >> 12) as usize],
                hex[((unit >> 8) & 15) as usize],
                hex[((unit >> 4) & 15) as usize],
                hex[(unit & 15) as usize],
            ];
            out.push_str(std::str::from_utf8(&repr).expect("ASCII escape"));
            return;
        }
    };
    out.push_str(short);
}

pub(super) fn quote_key(key: &str, out: &mut impl TextSink) {
    if crate::wtf16_escape::is_escaped(key) {
        let units: Vec<_> = crate::wtf16_escape::units(key).collect();
        quote_units(&units, out);
        return;
    }
    out.push_str("\"");
    let mut start = 0;
    while start < key.len() {
        let end = super::scan::find_first_escape(key.as_bytes(), start);
        out.push_str(&key[start..end]);
        if end == key.len() {
            break;
        }
        escape(u16::from(key.as_bytes()[end]), out);
        start = end + 1;
    }
    out.push_str("\"");
}

pub(super) fn quote_units(units: &[u16], out: &mut impl TextSink) {
    out.push_str("\"");
    let mut start = 0;
    let mut i = 0;
    while i < units.len() {
        let unit = units[i];
        match unit {
            0xd800..=0xdbff
                if units
                    .get(i + 1)
                    .is_some_and(|u| (0xdc00..=0xdfff).contains(u)) =>
            {
                i += 2;
                continue;
            }
            0..=0x1f | 0x22 | 0x5c | 0xd800..=0xdfff => {
                out.push_units(&units[start..i]);
                escape(unit, out);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push_units(&units[start..]);
    out.push_str("\"");
}
