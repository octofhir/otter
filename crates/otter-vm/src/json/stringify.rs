//! Iterative `JSON.stringify` walker with explicit cycle + depth
//! guards.
//!
//! The walker maintains a single output `String` plus a [`Frame`]
//! stack — one frame per `[` / `{` we have descended into. Each
//! frame remembers whether we still need a leading comma plus the
//! children remaining to emit. The active path doubles as the
//! cycle guard, so repeated siblings are legal.
//!
//! # Contents
//! - [`stringify`] — convenience entry returning `Option<String>`.
//! - [`stringify_with_options`] — the same with a programmable
//!   `space` indent.
//! - [`StringifyOptions`] — `space` indent (≤10 spaces or ≤10-char
//!   string).
//!
//! # Invariants
//! - Frames live on a `Vec` and pop in strict LIFO order.
//! - A shared heap borrow excludes collection while frames hold handles.
//! - Numeric typed arrays decode directly. A BigInt element rejects the
//!   operation before allocating any managed body.
//!
//! # See also
//! - [super::serialize] handles observable JS callbacks and replacers.

use crate::Value;
use crate::array::JsArray;
use crate::number::NumberValue;
use crate::object::JsObject;

use super::{JsonError, MAX_NESTING_DEPTH};

/// `JSON.stringify` options.
#[derive(Debug, Clone, Default)]
pub struct StringifyOptions {
    /// Indent per level (0–10 ASCII bytes). Empty means compact.
    indent: Vec<u8>,
}

impl StringifyOptions {
    /// Build a [`StringifyOptions`] from the JS `space` argument.
    pub fn from_space(space: &Value) -> Result<Self, JsonError> {
        Self::from_space_with_heap(space, None)
    }

    /// Same as [`from_space`] but with the heap available so Number /
    /// String wrapper objects can be unwrapped per §25.5.2.4 step 5.
    pub fn from_space_with_heap(
        space: &Value,
        gc_heap: Option<&otter_gc::GcHeap>,
    ) -> Result<Self, JsonError> {
        // §25.5.2.4 step 5 — unwrap Number / String wrapper objects.
        let unwrapped: Value;
        let space = if let Some(obj) = space.as_object()
            && let Some(heap) = gc_heap
        {
            if let Some(n) = crate::object::number_data(obj, heap) {
                unwrapped = Value::number(n);
                &unwrapped
            } else if let Some(s) = crate::object::string_data(obj, heap) {
                unwrapped = Value::string(s);
                &unwrapped
            } else {
                space
            }
        } else {
            space
        };
        if space.is_undefined() || space.is_null() {
            return Ok(Self::default());
        }
        if let Some(n) = space.as_number() {
            let f = n.as_f64();
            let count = if f.is_nan() || f <= 0.0 {
                0
            } else if f >= 10.0 {
                10
            } else {
                f.trunc() as usize
            };
            return Ok(Self {
                indent: vec![b' '; count],
            });
        }
        if let Some(s) = gc_heap.and_then(|h| space.as_string(h).map(|s| (s, h))) {
            let bytes = s.0.to_lossy_string(s.1).into_bytes();
            let take = bytes.len().min(10);
            return Ok(Self {
                indent: bytes[..take].to_vec(),
            });
        }
        // §25.5.2.4 step 8 — empty gap fallback.
        Ok(Self::default())
    }

    /// `true` when the output should be pretty-printed.
    fn pretty(&self) -> bool {
        !self.indent.is_empty()
    }
}

/// Convenience entry: serialises with no indent.
pub fn stringify(value: &Value, gc_heap: &otter_gc::GcHeap) -> Result<Option<String>, JsonError> {
    stringify_with_options(value, &StringifyOptions::default(), gc_heap)
}

/// Full entry. Returns `Some(text)` for a serialisable root value,
/// `None` for `undefined`/functions/etc. (matches spec).
pub fn stringify_with_options(
    value: &Value,
    options: &StringifyOptions,
    gc_heap: &otter_gc::GcHeap,
) -> Result<Option<String>, JsonError> {
    if !is_serialisable(value) {
        return Ok(None);
    }
    let mut out = String::new();
    let mut stack = Vec::new();
    emit_value(value, &mut out, &mut stack, gc_heap)?;
    drive(&mut out, &mut stack, options, gc_heap)?;
    Ok(Some(out))
}

/// One frame on the iterative-walk stack.
enum Frame {
    Array {
        arr: JsArray,
        idx: usize,
        had_member: bool,
    },
    Object {
        obj: JsObject,
        entries: std::vec::IntoIter<(String, Value)>,
        had_member: bool,
    },
}

/// Iterative driver: pulls work off the frame stack until empty.
fn drive(
    out: &mut String,
    stack: &mut Vec<Frame>,
    options: &StringifyOptions,
    gc_heap: &otter_gc::GcHeap,
) -> Result<(), JsonError> {
    loop {
        let depth = stack.len();
        let Some(top) = stack.last_mut() else {
            return Ok(());
        };
        match top {
            Frame::Array {
                arr,
                idx,
                had_member,
            } => {
                if *idx >= crate::array::len(*arr, gc_heap) {
                    if options.pretty() && *had_member {
                        write_indent(out, &options.indent, depth - 1);
                    }
                    out.push(']');
                    stack.pop();
                    continue;
                }
                let elem = crate::array::get(*arr, gc_heap, *idx);
                *idx += 1;
                if *had_member {
                    out.push(',');
                } else {
                    *had_member = true;
                }
                if options.pretty() {
                    write_indent(out, &options.indent, depth);
                }
                // Spec: undefined / function / symbol in array → null.
                if !is_serialisable(&elem) {
                    out.push_str("null");
                    continue;
                }
                emit_value(&elem, out, stack, gc_heap)?;
            }
            Frame::Object {
                entries,
                had_member,
                ..
            } => {
                let Some((key, value)) = entries.next() else {
                    if options.pretty() && *had_member {
                        write_indent(out, &options.indent, depth - 1);
                    }
                    out.push('}');
                    stack.pop();
                    continue;
                };
                if *had_member {
                    out.push(',');
                } else {
                    *had_member = true;
                }
                if options.pretty() {
                    write_indent(out, &options.indent, depth);
                }
                write_string_literal(out, &key);
                out.push(':');
                if options.pretty() {
                    out.push(' ');
                }
                emit_value(&value, out, stack, gc_heap)?;
            }
        }
    }
}

/// Emit one value: leaves write directly into `out`; containers
/// open the bracket and push a frame on `stack`.
fn emit_value(
    value: &Value,
    out: &mut String,
    stack: &mut Vec<Frame>,
    gc_heap: &otter_gc::GcHeap,
) -> Result<(), JsonError> {
    if value.is_null() {
        out.push_str("null");
    } else if value.is_undefined() || value.is_hole() {
        // Top-level `undefined` filtered upstream; nested also routes
        // to `null` upstream — belt-and-braces.
        out.push_str("null");
    } else if let Some(b) = value.as_boolean() {
        out.push_str(if b { "true" } else { "false" });
    } else if let Some(n) = value.as_number() {
        write_number(out, n);
    } else if value.is_big_int() {
        return Err(JsonError::BigInt);
    } else if let Some(s) = value.as_string(gc_heap) {
        write_string_literal(out, &s.to_key_spelling(gc_heap));
    } else if let Some(arr) = value.as_array() {
        if stack.len() >= MAX_NESTING_DEPTH {
            return Err(JsonError::TooDeep {
                limit: MAX_NESTING_DEPTH,
            });
        }
        if stack
            .iter()
            .any(|frame| matches!(frame, Frame::Array { arr: parent, .. } if *parent == arr))
        {
            return Err(JsonError::Cyclic);
        }
        out.push('[');
        stack.push(Frame::Array {
            arr,
            idx: 0,
            had_member: false,
        });
    } else if let Some(obj) = value.as_object() {
        // §25.5.2 Date instances expose `[[DateValue]]`.
        if let Some(time) = crate::object::date_data(obj, gc_heap) {
            match crate::date::to_iso_string(time) {
                Some(s) => write_string_literal(out, &s),
                None => out.push_str("null"),
            }
            return Ok(());
        }
        if stack.len() >= MAX_NESTING_DEPTH {
            return Err(JsonError::TooDeep {
                limit: MAX_NESTING_DEPTH,
            });
        }
        if stack
            .iter()
            .any(|frame| matches!(frame, Frame::Object { obj: parent, .. } if *parent == obj))
        {
            return Err(JsonError::Cyclic);
        }
        out.push('{');
        // §25.5.2.4 SerializeJSONObject step 4 — enumerable own string keys.
        let entries: Vec<(String, Value)> = crate::object::with_properties(obj, gc_heap, |p| {
            p.enumerable_data_iter()
                .filter(|(_, value)| is_serialisable(value))
                .map(|(k, v)| (k.to_string(), v))
                .collect()
        });
        stack.push(Frame::Object {
            entries: entries.into_iter(),
            had_member: false,
            obj,
        });
    } else if let Some(ta) = value.as_typed_array(gc_heap) {
        // §25.5.2 — TypedArrays serialise like array-likes.
        if stack.len() >= MAX_NESTING_DEPTH {
            return Err(JsonError::TooDeep {
                limit: MAX_NESTING_DEPTH,
            });
        }
        out.push('[');
        let len = ta.length(gc_heap);
        for i in 0..len {
            if i > 0 {
                out.push(',');
            }
            if let Some(bits) = ta.element_bits(gc_heap, i) {
                let number = ta.kind().decode_number(bits).ok_or(JsonError::BigInt)?;
                write_number(out, number);
            } else {
                out.push_str("null");
            }
        }
        out.push(']');
    } else {
        // Symbols, functions, Map / Set / Weak collections, etc.
        // — render as `null` per §25.5.2 + foundation fallback.
        out.push_str("null");
    }
    Ok(())
}

fn is_serialisable(value: &Value) -> bool {
    !(value.is_undefined()
        || value.is_function()
        || value.is_closure()
        || value.is_bound_function()
        || value.is_native_function()
        || value.is_iterator()
        || value.is_regexp()
        || value.is_class_constructor())
}

fn write_number(out: &mut String, n: NumberValue) {
    let f = n.as_f64();
    if !f.is_finite() {
        out.push_str("null");
        return;
    }
    if f == 0.0 {
        out.push('0');
        return;
    }
    out.push_str(&n.to_display_string());
}

/// Hand-rolled JSON string encoder over a key spelling (see
/// [`otter_bytecode::wtf16`]). A spelling that escapes a lone surrogate
/// quotes over its code units, so the surrogate prints as `\uXXXX`.
/// Any other spelling bulk-skips clean ASCII spans via
/// [`super::scan::find_first_escape`] (8 bytes/iteration) and only
/// enters the per-byte escape switch for `"`, `\\`, or control
/// characters. Non-ASCII (≥ 0x80) bytes are forwarded verbatim — UTF-8
/// lead and continuation bytes are clean from the JSON-string viewpoint.
///
/// Spec: <https://tc39.es/ecma262/#sec-quotejsonstring> §25.5.2.2
fn write_string_literal(out: &mut String, s: &str) {
    use std::fmt::Write as _;
    if otter_bytecode::wtf16::is_escaped(s) {
        let units: Vec<u16> = otter_bytecode::wtf16::units(s).collect();
        super::output::quote_units(&units, out);
        return;
    }
    out.push('"');
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut copy_from = 0;
    while i < bytes.len() {
        i = super::scan::find_first_escape_pub(bytes, i);
        if i >= bytes.len() {
            break;
        }
        if copy_from < i {
            out.push_str(&s[copy_from..i]);
        }
        let b = bytes[i];
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x08 => out.push_str("\\b"),
            0x0C => out.push_str("\\f"),
            _ => {
                // Remaining bytes hit by the scanner are 0x00..=0x1F
                // control characters that have no shorthand escape.
                let _ = write!(out, "\\u{b:04x}");
            }
        }
        i += 1;
        copy_from = i;
    }
    if copy_from < bytes.len() {
        out.push_str(&s[copy_from..]);
    }
    out.push('"');
}

fn write_indent(out: &mut String, indent: &[u8], depth: usize) {
    out.push('\n');
    let slice = std::str::from_utf8(indent).unwrap_or("");
    for _ in 0..depth {
        out.push_str(slice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::number::NumberValue;

    #[test]
    fn options_space_clamped_to_ten() {
        let opts = StringifyOptions::from_space(&Value::number(NumberValue::from_i32(20))).unwrap();
        assert_eq!(opts.indent.len(), 10);
        let opts = StringifyOptions::from_space(&Value::number(NumberValue::from_i32(-5))).unwrap();
        assert_eq!(opts.indent.len(), 0);
    }

    #[test]
    fn options_string_truncated_to_ten_bytes() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let s = crate::string::JsString::from_str("xxxxxxxxxxYYYY", &mut heap).unwrap();
        let opts = StringifyOptions::from_space_with_heap(&Value::string(s), Some(&heap)).unwrap();
        assert_eq!(opts.indent.len(), 10);
    }

    #[test]
    fn write_string_literal_handles_escapes() {
        let mut s = String::new();
        write_string_literal(&mut s, "a\nb\\c\"d");
        assert_eq!(s, "\"a\\nb\\\\c\\\"d\"");
    }

    #[test]
    fn write_string_literal_handles_control_chars() {
        let mut s = String::new();
        write_string_literal(&mut s, "\x01\x1F");
        assert_eq!(s, "\"\\u0001\\u001f\"");
    }

    #[test]
    fn typed_array_numbers_and_bigints_do_not_allocate_during_serialization() {
        use crate::binary::{JsArrayBuffer, JsTypedArray, TypedArrayKind};
        let mut heap = crate::object::fixture_heap();
        for kind in [TypedArrayKind::Float64, TypedArrayKind::BigUint64] {
            let buffer = JsArrayBuffer::new(&mut heap, 24).unwrap();
            let array = JsTypedArray::new(&mut heap, buffer, kind, 0, 3).unwrap();
            for (index, number) in [1.5_f64, -0.0, f64::NAN].into_iter().enumerate() {
                array.set_element_bits(&mut heap, index, number.to_bits());
            }
            let before = heap.gc_stats().alloc_bytes_total;
            let output = stringify(&Value::typed_array(array), &heap);
            if kind.is_bigint() {
                assert!(matches!(output, Err(JsonError::BigInt)));
            } else {
                assert_eq!(output.unwrap().as_deref(), Some("[1.5,0,null]"));
            }
            assert_eq!(heap.gc_stats().alloc_bytes_total, before);
        }
    }

    #[test]
    fn repeated_array_siblings_are_legal_but_an_active_ancestor_is_cyclic() {
        let mut heap = crate::object::fixture_heap();
        let root = crate::json::parse("[[null],null]", &mut heap).unwrap();
        let outer = root.as_array().unwrap();
        let child = crate::array::get(outer, &heap, 0);
        crate::array::set(outer, &mut heap, 1, child).unwrap();
        assert_eq!(
            stringify(&root, &heap).unwrap().as_deref(),
            Some("[[null],[null]]")
        );
        crate::array::set(child.as_array().unwrap(), &mut heap, 0, root).unwrap();
        assert!(matches!(stringify(&root, &heap), Err(JsonError::Cyclic)));
    }

    #[test]
    fn cycle_detection_handles_self_reference() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let mut obj = crate::object::alloc_object_old_for_fixture(&mut heap).unwrap();
        let self_ref = Value::object(obj);
        assert!(
            crate::object::define_own_property_in_place(
                &mut obj,
                &mut heap,
                "self",
                crate::object::PropertyDescriptor::data(self_ref, true, true, true)
            )
            .expect("fixture property allocation")
        );
        let err = stringify(&Value::object(obj), &heap).unwrap_err();
        assert!(matches!(err, JsonError::Cyclic));
    }
}
