//! Place repeated flat JSON records and their strings in one nursery reservation.
//!
//! # Contents
//! - Match property spellings against the last materialized record layout.
//! - Reuse the resolved shape and field scratch across sibling array records.
//! - [RecordPage] owns unpublished bodies outside the cage. String tails
//!   borrow the input until placement. Numeric slots do not split a run.
//!
//! # Invariants
//! - Every property, delimiter and value is checked before any cell is placed.
//! - A first miss leaves the parser at the first property. A later miss
//!   leaves it just after the last completed record, before its delimiter.
//! - Siblings have the same checked depth. Each overwrites every value
//!   before publication. Failed rows drop the pending bodies in Rust.
//! - The input bytes belong to the Rust caller. Finding a shape, planning
//!   cells and placing them in an existing buffer cannot collect.
//! - Only inline layouts qualify. Field-type observations run before publication.
//!
//! # See also
//! - [`crate::json::record`] resolves ordinary property layouts.
//! - [`super::read_number`] owns the number grammar for both paths.

use otter_gc::GcHeap;

use super::{Builder, Cursor, read_number};
use crate::Value;
use crate::json::record::MAX_RECORD_FIELDS;
use crate::object::{self, shape_interner::ShapeInterner};
use crate::string::gc_body::JsStringBody;

struct PendingString<'a> {
    text: &'a [u8],
    body: JsStringBody,
    field: u8,
    capacity: u8,
}

/// Bounded by the parser's transition budget. Only the initialized
/// prefix is read. Publishing takes each owner, leaving vacant slots
/// for the next row. A parse failure drops the whole page.
struct RecordPage<'a> {
    body: Option<object::ObjectBody>,
    fields: [Value; MAX_RECORD_FIELDS],
    strings: [Option<PendingString<'a>>; MAX_RECORD_FIELDS],
    used: usize,
}

impl<'a> RecordPage<'a> {
    fn push(&mut self, item: PendingString<'a>) {
        self.strings[self.used] = Some(item);
        self.used += 1;
    }

    fn publish(&mut self, carve: &mut otter_gc::CellCarve<'_>, count: usize) -> Value {
        let mut pending = &mut self.strings[..self.used];
        while let Some(first) = pending.first() {
            let capacity = first.as_ref().unwrap().capacity;
            let mut len = 1;
            if capacity != 0 {
                while len < pending.len() && pending[len].as_ref().unwrap().capacity == capacity {
                    len += 1;
                }
            }
            let (run, rest) = pending.split_at_mut(len);
            pending = rest;
            if len == 1 {
                let item = run[0].take().unwrap();
                self.fields[item.field as usize] = Value::string_gc(carve.place_inline_words(
                    item.body,
                    item.text.len(),
                    item.text.iter().copied(),
                ));
                continue;
            }
            let fields = &mut self.fields;
            match capacity {
                4 => place_strings::<4>(carve, run, fields),
                12 => place_strings::<12>(carve, run, fields),
                20 => place_strings::<20>(carve, run, fields),
                28 => place_strings::<28>(carve, run, fields),
                36 => place_strings::<36>(carve, run, fields),
                _ => unreachable!("short aligned string capacity"),
            }
        }
        self.used = 0;
        Value::object(object::place_inline_object(
            carve,
            self.body.take().unwrap(),
            &self.fields[..count],
            true,
        ))
    }
}

/// Called after the opening brace and the depth check.
pub(super) fn try_records<'input>(
    cursor: &mut Cursor<'input>,
    heap: &mut GcHeap,
    parent: Option<&mut Builder<'input>>,
) -> Option<Value> {
    let shape = ShapeInterner::handle_for_id(heap, cursor.last_layout.shape?)?;
    let count = cursor.last_layout.keys.len();
    let capacity = object::shape_body::inline_capacity_of(shape);
    if count == 0 || count > capacity {
        return None;
    }
    // No managed allocation can collect until this run ends. In particular,
    // exhausting the nursery reservation hands the row back to the builder.
    let input = cursor.text.as_bytes();
    const { assert!(MAX_RECORD_FIELDS <= u8::MAX as usize) };
    let mut page = RecordPage {
        body: None,
        fields: [Value::undefined(); MAX_RECORD_FIELDS],
        strings: [const { None }; MAX_RECORD_FIELDS],
        used: 0,
    };
    let mut try_one = |cursor: &mut Cursor<'input>| {
        page.body = Some(object::empty_object_body(shape));
        let mut bytes = object::object_cell_bytes(capacity);
        for index in 0..count {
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
            match cursor.peek()? {
                b'"' => {
                    let begin = cursor.pos + 1;
                    let end = crate::json::scan::find_ascii_end(input, begin);
                    let string = &input[begin..end];
                    if input.get(end) != Some(&b'"') || string.len() > u32::MAX as usize {
                        return None;
                    }
                    cursor.pos = end + 1;
                    let stride = GcHeap::cell_bytes::<JsStringBody>(string.len());
                    bytes = bytes.checked_add(stride)?;
                    let tail =
                        stride - otter_gc::page::inline_offset::<JsStringBody, u8>() as usize;
                    page.push(PendingString {
                        field: index as u8,
                        text: string,
                        body: JsStringBody::seq(true, string.len() as u32),
                        capacity: if tail <= 36 { tail as u8 } else { 0 },
                    });
                }
                b'-' | b'0'..=b'9' => page.fields[index] = Value::number(read_number(cursor).ok()?),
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
                    page.fields[index] = value;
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
        let record = page.publish(&mut carve, count);
        debug_assert_eq!(carve.remaining(), 0);
        Some(record)
    };

    let start = cursor.pos;
    let Some(mut record) = try_one(cursor) else {
        cursor.pos = start;
        return None;
    };
    if let Some(Builder::Array { elements, .. }) = parent {
        // The enclosing loop folds the last record into its parent. Only
        // consume a comma when the next sibling completes in this run.
        while input[cursor.pos..].starts_with(b",{") {
            let end = cursor.pos;
            cursor.pos += 2;
            let Some(next) = try_one(cursor) else {
                cursor.pos = end;
                break;
            };
            elements.push(record);
            record = next;
        }
    }
    Some(record)
}

fn place_strings<const N: usize>(
    carve: &mut otter_gc::CellCarve<'_>,
    strings: &mut [Option<PendingString<'_>>],
    output: &mut [Value],
) {
    carve.place_inline_run(
        strings.iter_mut().map(|slot| {
            let item = slot.take().unwrap();
            let mut tail = [0u8; N];
            tail[..item.text.len()].copy_from_slice(item.text);
            (item.field, item.body, tail)
        }),
        |field, cell| output[field as usize] = Value::string_gc(cell),
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn repeated_rows_recheck_unicode_escapes_whitespace_and_primitive_kinds() {
        let mut heap = crate::object::fixture_heap();
        heap.set_gc_stress(0, false);
        heap.set_tenure_all(false);
        assert!(
            heap.ensure_machine_allocation_with_roots(4096, &mut |_| {})
                .unwrap()
        );
        let input = r#"[{"a":"hello","b":"world","c":3,"d":true},
                        {"a":"hello","b":"é","c":"\\","d":null},
                        { "a" :false,"b":-1,"c":"","d":"abc"},
                        {"a":"abcd","b":"x","c":"\\","d":"界"}]"#;
        let expected: String = input.split_whitespace().collect();
        let value = crate::json::parse(input, &mut heap).unwrap();
        assert_eq!(
            crate::json::stringify(&value, &heap).unwrap().unwrap(),
            expected
        );
        for invalid in [r#""\q""#, "\"bad\ttext\"", "\"unterminated"] {
            let input = format!(r#"[{{"a":"ok","b":"ok"}},{{"a":"ok","b":{invalid}}}]"#);
            assert!(crate::json::parse(&input, &mut heap).is_err());
        }
    }

    #[test]
    fn sibling_runs_replace_field_kinds_and_stop_before_unmatched_input() {
        let mut heap = crate::object::fixture_heap();
        heap.set_gc_stress(0, false);
        heap.set_tenure_all(false);
        assert!(
            heap.ensure_machine_allocation_with_roots(4096, &mut |_| {})
                .unwrap()
        );
        let prefix =
            r#"[{"k":0,"v":1},{"k":"hello","v":"world"},{"k":false,"v":null},{"k":1.5,"v":"z"}"#;
        for suffix in [
            r#",{"k":[2],"v":3}]"#,
            r#",{"v":9,"k":1}]"#,
            r#",{"k":"界","v":false}]"#,
            r#",true,{},[1]]"#,
            "]",
        ] {
            let input = format!("{prefix}{suffix}");
            let value = crate::json::parse(&input, &mut heap).unwrap();
            assert_eq!(
                crate::json::stringify(&value, &heap).unwrap().unwrap(),
                input
            );
        }
        for suffix in [
            r#",{"k":01,"v":false}]"#,
            r#",{"k":9,"v":}]"#,
            ",]",
            ",{",
            "",
        ] {
            assert!(crate::json::parse(&format!("{prefix}{suffix}"), &mut heap).is_err());
        }
    }

    #[test]
    fn full_page_then_sparse_strings_preserve_field_indices() {
        let mut heap = crate::object::fixture_heap();
        heap.set_gc_stress(0, false);
        heap.set_tenure_all(false);
        assert!(
            heap.ensure_machine_allocation_with_roots(16384, &mut |_| {})
                .unwrap()
        );
        let row = |step| {
            let fields = (0..super::MAX_RECORD_FIELDS)
                .map(|i| {
                    if i % step == 0 {
                        format!(r#""k{i}":"v{i}""#)
                    } else {
                        format!(r#""k{i}":{i}"#)
                    }
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", fields.join(","))
        };
        let input = format!("[{},{},{},{}]", row(1), row(1), row(3), row(1));
        let value = crate::json::parse(&input, &mut heap).unwrap();
        assert_eq!(
            crate::json::stringify(&value, &heap).unwrap().unwrap(),
            input
        );
    }

    #[test]
    fn repeated_rows_mix_equal_stride_runs_with_other_fields() {
        let mut heap = crate::object::fixture_heap();
        heap.set_gc_stress(0, false);
        heap.set_tenure_all(false);
        assert!(
            heap.ensure_machine_allocation_with_roots(4096, &mut |_| {})
                .unwrap()
        );
        for max in [4usize, 12, 20, 28, 36, 44] {
            let a = "a".repeat(max.saturating_sub(7));
            let b = "b".repeat(max);
            let c = "c".repeat(max + 1);
            let row = format!(r#"{{"a":"{a}","n":123,"b":"{b}","c":"{c}","d":"{c}"}}"#);
            let input = format!("[{row},{row},{row}]");
            let value = crate::json::parse(&input, &mut heap).unwrap();
            assert_eq!(
                crate::json::stringify(&value, &heap).unwrap().unwrap(),
                input
            );
        }
    }
}
