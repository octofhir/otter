//! Place repeated flat JSON records and their strings in one nursery reservation.
//!
//! # Contents
//! - Match property spellings against the last materialized record layout.
//! - Read primitive fields and compute the exact sizes of all new cells.
//!
//! # Invariants
//! - Every property, delimiter and value is checked before any cell is placed.
//! - A miss leaves the surrounding parser at the first property.
//! - The input bytes belong to the Rust caller. Finding a shape, planning
//!   cells and placing them in an existing buffer cannot collect.
//! - Only inline layouts qualify. Field-type observations run before publication.
//!
//! # See also
//! - [`crate::json::record`] resolves ordinary property layouts.
//! - [`super::read_number`] owns the number grammar for both paths.

use otter_gc::GcHeap;

use super::{Cursor, read_number};
use crate::Value;
use crate::json::record::MAX_RECORD_FIELDS;
use crate::object::{self, shape_interner::ShapeInterner};
use crate::string::gc_body::{JsStringBody, place_latin1};

#[derive(Clone, Copy)]
enum Field<'a> {
    Primitive(Value),
    Ascii(&'a [u8]),
}

/// Called after the opening brace and the depth check.
pub(super) fn try_record(cursor: &mut Cursor<'_>, heap: &mut GcHeap) -> Option<Value> {
    let shape = ShapeInterner::handle_for_id(heap, cursor.last_layout.shape?)?;
    let count = cursor.last_layout.keys.len();
    let capacity = object::shape_body::inline_capacity_of(shape);
    if count == 0 || count > capacity {
        return None;
    }
    let start = cursor.pos;
    let result = (|| {
        let input = cursor.text.as_bytes();
        let mut fields = [Field::Primitive(Value::undefined()); MAX_RECORD_FIELDS];
        let mut bytes = object::object_cell_bytes(capacity);
        for (index, field) in fields[..count].iter_mut().enumerate() {
            cursor.skip_ws();
            let key = cursor.last_layout.keys[index].as_bytes();
            if cursor.peek()? != b'"' {
                return None;
            }
            let rest = input.get(cursor.pos + 1..)?.strip_prefix(key)?;
            if rest.first() != Some(&b'"') {
                return None;
            }
            cursor.pos += key.len() + 2;
            cursor.skip_ws();
            if cursor.peek()? != b':' {
                return None;
            }
            cursor.pos += 1;
            cursor.skip_ws();
            *field = match cursor.peek()? {
                b'"' => {
                    let begin = cursor.pos + 1;
                    let end = crate::json::scan::find_first_escape(input, begin);
                    let string = &input[begin..end];
                    if input.get(end) != Some(&b'"')
                        || !string.is_ascii()
                        || string.len() > u32::MAX as usize
                    {
                        return None;
                    }
                    cursor.pos = end + 1;
                    bytes = bytes.checked_add(GcHeap::cell_bytes::<JsStringBody>(string.len()))?;
                    Field::Ascii(string)
                }
                b'-' | b'0'..=b'9' => Field::Primitive(Value::number(read_number(cursor).ok()?)),
                b't' | b'f' | b'n' => {
                    let (token, value): (&[u8], _) = match input[cursor.pos] {
                        b't' => (b"true", Value::boolean(true)),
                        b'f' => (b"false", Value::boolean(false)),
                        _ => (b"null", Value::null()),
                    };
                    if !input[cursor.pos..].starts_with(token) {
                        return None;
                    }
                    cursor.pos += token.len();
                    Field::Primitive(value)
                }
                _ => return None,
            };
            cursor.skip_ws();
            if cursor.peek()? != if index + 1 == count { b'}' } else { b',' } {
                return None;
            }
            cursor.pos += 1;
        }
        let mut carve = heap.carve(bytes)?;
        let mut values = [Value::undefined(); MAX_RECORD_FIELDS];
        for (slot, field) in values.iter_mut().zip(&fields[..count]) {
            *slot = match field {
                Field::Primitive(value) => *value,
                Field::Ascii(string) => Value::string_gc(place_latin1(heap, &mut carve, string)),
            };
        }
        let record = object::place_inline_object(heap, &mut carve, shape, &values[..count], true);
        debug_assert_eq!(carve.remaining(), 0);
        Some(Value::object(record))
    })();
    if result.is_none() {
        cursor.pos = start;
    }
    result
}
