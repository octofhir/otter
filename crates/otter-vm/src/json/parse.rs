//! Strict, hand-rolled `JSON.parse`.
//!
//! No `serde_json` — measured to be 3-5× slower on the JS shapes
//! we serialize. We walk a byte cursor over `&[u8]` and only
//! decode UTF-8 when we lift a JSON string into a [`JsString`].
//! Strings with `\uXXXX` escapes go through a small WTF-16 buffer
//! so surrogate pairs round-trip losslessly.
//!
//! # Contents
//! - [`parse`] — public entry, byte cursor → [`Value`].
//! - [`ParseError`] distinguishes byte-position syntax errors from actual OOM.
//!
//! # Invariants
//! - Fresh ordinary object fields use complete CreateDataProperty descriptors;
//!   allocation failure retains its original typed cause.
//! - Small records can be born with their complete interned layout. Other
//!   records install their data properties in input order.
//! - Unescaped keys borrow their spelling from the input until the object
//!   is materialized. Escaped keys own their decoded spelling.
//! - Parsed arrays use the ordinary dense storage constructor. Reviver source
//!   spans belong to the separate primitive-token tree.
//! - Recursion-free. Object / array bodies live on a Rust stack of
//!   builder frames capped at [`super::MAX_NESTING_DEPTH`] levels.
//! - Strict spec: trailing commas, comments, single quotes, leading
//!   `+`, leading zeros, NaN / Infinity / undefined / hex literals
//!   — all rejected.
//! - Short decimals round once from an exact significand and power of ten.
//! - Numeric overflow falls back to `f64::INFINITY` per IEEE-754
//!   round-toward-infinity.

mod flat;

use std::borrow::Cow;

use otter_gc::heap::RootSlotVisitor;

use crate::Value;
use crate::number::NumberValue;
use crate::rooting::RootScopeExt;
use crate::string::JsString;

use super::MAX_NESTING_DEPTH;

/// Syntax failure or an actual allocator refusal during parsing.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ParseError {
    /// Malformed JSON with an exact source byte offset.
    #[error("{message} at byte {position}")]
    Syntax {
        /// Diagnostic body.
        message: String,
        /// Zero-based byte offset.
        position: usize,
    },
    /// The original collector allocation failure.
    #[error(transparent)]
    OutOfMemory(#[from] otter_gc::OutOfMemory),
}

impl ParseError {
    fn at(pos: usize, message: impl Into<String>) -> Self {
        Self::Syntax {
            message: message.into(),
            position: pos,
        }
    }
}

/// Builder frame for the iterative parser. Each frame represents
/// a `[` or `{` we've descended into and is responsible for
/// stitching its children together.
enum Builder<'input> {
    Array {
        elements: Vec<Value>,
        // `true` once we've emitted at least one element so the
        // separator state machine knows whether to demand a `,`.
        has_member: bool,
    },
    Object {
        entries: Vec<(Cow<'input, str>, Value)>,
        // The most recently parsed key, awaiting its value. `None`
        // before the next key starts.
        pending_key: Option<Cow<'input, str>>,
        has_member: bool,
    },
}

/// Source-span mirror of a parsed JSON value, used to feed the
/// reviver `context.source` argument (ECMA-262 §25.5.1, the
/// `json-parse-with-source` proposal). Only primitive leaves carry a
/// source string; containers exist purely for navigation.
#[derive(Debug, Clone)]
pub(crate) enum SourceNode {
    /// Verbatim, whitespace-trimmed source text of a primitive token.
    Primitive(String),
    Array(Vec<SourceNode>),
    Object(Vec<(String, SourceNode)>),
}

impl SourceNode {
    /// The `source` text for this node, present only for primitives.
    pub(crate) fn source(&self) -> Option<&str> {
        match self {
            SourceNode::Primitive(s) => Some(s),
            _ => None,
        }
    }

    /// Child node for array index `idx`, if this is an array node.
    pub(crate) fn array_child(&self, idx: usize) -> Option<&SourceNode> {
        match self {
            SourceNode::Array(items) => items.get(idx),
            _ => None,
        }
    }

    /// Child node for object key `key` (last occurrence wins, mirroring
    /// `JSON.parse`'s last-key-wins materialisation).
    pub(crate) fn object_child(&self, key: &str) -> Option<&SourceNode> {
        match self {
            SourceNode::Object(pairs) => pairs.iter().rev().find(|(k, _)| k == key).map(|(_, n)| n),
            _ => None,
        }
    }
}

/// Build the [`SourceNode`] tree for already-validated JSON `text`.
/// Returns `None` only if the text is unexpectedly malformed or
/// nesting exceeds [`MAX_NESTING_DEPTH`]; callers fall back to a
/// source-less reviver walk in that case.
pub(crate) fn parse_source_tree(text: &str) -> Option<SourceNode> {
    let mut sc = SourceScanner {
        bytes: text.as_bytes(),
        pos: 0,
    };
    sc.skip_ws();
    let node = sc.scan_value(0)?;
    sc.skip_ws();
    if sc.pos == sc.bytes.len() {
        Some(node)
    } else {
        None
    }
}

struct SourceScanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl SourceScanner<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.pos += 1;
        }
    }

    fn scan_value(&mut self, depth: usize) -> Option<SourceNode> {
        if depth >= MAX_NESTING_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'{' => self.scan_object(depth),
            b'[' => self.scan_array(depth),
            b'"' => {
                let start = self.pos;
                self.skip_string()?;
                let span = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                Some(SourceNode::Primitive(span.to_string()))
            }
            _ => {
                let start = self.pos;
                // Number / true / false / null — read until a
                // structural / whitespace delimiter.
                while let Some(b) = self.peek() {
                    if matches!(b, b',' | b']' | b'}' | b' ' | b'\n' | b'\r' | b'\t') {
                        break;
                    }
                    self.pos += 1;
                }
                if self.pos == start {
                    return None;
                }
                let span = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                Some(SourceNode::Primitive(span.to_string()))
            }
        }
    }

    fn scan_array(&mut self, depth: usize) -> Option<SourceNode> {
        self.pos += 1; // consume '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(SourceNode::Array(items));
        }
        loop {
            let node = self.scan_value(depth + 1)?;
            items.push(node);
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                    self.skip_ws();
                }
                b']' => {
                    self.pos += 1;
                    return Some(SourceNode::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn scan_object(&mut self, depth: usize) -> Option<SourceNode> {
        self.pos += 1; // consume '{'
        let mut pairs = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(SourceNode::Object(pairs));
        }
        loop {
            self.skip_ws();
            if self.peek()? != b'"' {
                return None;
            }
            let key = self.scan_key()?;
            self.skip_ws();
            if self.peek()? != b':' {
                return None;
            }
            self.pos += 1; // consume ':'
            let node = self.scan_value(depth + 1)?;
            pairs.push((key, node));
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(SourceNode::Object(pairs));
                }
                _ => return None,
            }
        }
    }

    /// Read and decode an object key string (positioned on the opening
    /// quote) for use as a property-name lookup key.
    fn scan_key(&mut self) -> Option<String> {
        let start = self.pos;
        self.skip_string()?;
        let raw = std::str::from_utf8(&self.bytes[start + 1..self.pos - 1]).ok()?;
        Some(decode_json_string(raw))
    }

    /// Advance past a string literal (positioned on the opening quote),
    /// honouring backslash escapes. Leaves `pos` just after the
    /// closing quote.
    fn skip_string(&mut self) -> Option<()> {
        self.pos += 1; // opening quote
        while let Some(b) = self.peek() {
            self.pos += 1;
            match b {
                b'"' => return Some(()),
                b'\\' => {
                    // Skip the escaped unit; `\uXXXX` advances 4 more.
                    match self.peek()? {
                        b'u' => self.pos += 5,
                        _ => self.pos += 1,
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// Minimal JSON string unescape for object-key matching, as a key
/// spelling. Covers the standard short escapes plus BMP `\uXXXX`;
/// surrogate pairs combine and a lone surrogate stays exact.
fn decode_json_string(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let units: Vec<u16> = raw.encode_utf16().collect();
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let c = units[i];
        if c != b'\\' as u16 {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        let Some(&esc) = units.get(i) else { break };
        match esc {
            0x75 => {
                // \uXXXX
                let hex: String = units[i + 1..(i + 5).min(units.len())]
                    .iter()
                    .filter_map(|&u| char::from_u32(u as u32))
                    .collect();
                if let Ok(cp) = u16::from_str_radix(&hex, 16) {
                    out.push(cp);
                    i += 5;
                } else {
                    out.push(esc);
                    i += 1;
                }
            }
            0x62 => {
                out.push(0x08);
                i += 1;
            } // \b
            0x66 => {
                out.push(0x0C);
                i += 1;
            } // \f
            0x6E => {
                out.push(0x0A);
                i += 1;
            } // \n
            0x72 => {
                out.push(0x0D);
                i += 1;
            } // \r
            0x74 => {
                out.push(0x09);
                i += 1;
            } // \t
            _ => {
                out.push(esc);
                i += 1;
            }
        }
    }
    crate::wtf16_escape::encode(&out)
}

/// Strict `JSON.parse` over `text`, with no caller-owned GC roots.
/// Objects come back with a null prototype; the native entry point
/// applies [`install_object_prototype`] afterwards.
pub fn parse(text: &str, gc_heap: &mut otter_gc::GcHeap) -> Result<Value, ParseError> {
    let mut external_visit = |_visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {};
    parse_with_roots(text, gc_heap, &mut external_visit, None)
}

/// Strict `JSON.parse` with an explicit GC root visitor for caller-owned
/// runtime/native/frame roots.
///
/// `object_proto`, when `Some`, is installed as the `[[Prototype]]` of every
/// ordinary object as it is constructed, so the realm `%Object.prototype%` is
/// in place without a second tree walk over the result (§25.5.1). `None` leaves
/// freshly parsed objects null-prototype for callers that have no realm handle.
pub(crate) fn parse_with_roots(
    text: &str,
    gc_heap: &mut otter_gc::GcHeap,
    external_visit: &mut RootSlotVisitor<'_>,
    object_proto: Option<Value>,
) -> Result<Value, ParseError> {
    // The collector rewrites the rooted slot through its address; readers
    // share it as a `Cell` so no reference assumes it stays unchanged.
    let prototype = std::cell::Cell::new(object_proto.unwrap_or_else(Value::null));
    let mut roots = otter_gc::RootScope::new(gc_heap);
    // SAFETY: the canonical prototype slot precedes the guard and remains
    // stationary through every string/container allocation and root lookup.
    unsafe {
        roots.add_value(&mut *prototype.as_ptr());
    }
    let mut cursor = Cursor {
        text,
        pos: 0,
        record_transitions: super::record::NEW_TRANSITIONS_PER_PARSE,
        last_layout: Default::default(),
    };
    cursor.skip_ws();
    let value = read_value(&mut cursor, gc_heap, external_visit, &prototype)?;
    cursor.skip_ws();
    if cursor.pos != text.len() {
        return Err(ParseError::at(cursor.pos, "unexpected trailing content"));
    }
    Ok(value)
}

struct Cursor<'a> {
    text: &'a str,
    pos: usize,
    record_transitions: u8,
    last_layout: super::record::LastLayout<'a>,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn expect(&mut self, byte: u8, expected: &'static str) -> Result<(), ParseError> {
        match self.peek() {
            Some(b) if b == byte => {
                self.pos += 1;
                Ok(())
            }
            Some(_) => Err(ParseError::at(self.pos, format!("expected {expected}"))),
            None => Err(ParseError::at(
                self.pos,
                format!("unexpected end of input, expected {expected}"),
            )),
        }
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\n' | b'\r' | b'\t') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }
}

/// Drive the iterative parser. The input is a single value
/// (primitive or compound); compound builders live on `stack`.
fn read_value(
    cursor: &mut Cursor<'_>,
    gc_heap: &mut otter_gc::GcHeap,
    external_visit: &mut RootSlotVisitor<'_>,
    object_proto: &std::cell::Cell<Value>,
) -> Result<Value, ParseError> {
    let mut stack = Vec::with_capacity(8);
    let result = read_step(cursor, &mut stack, gc_heap, external_visit, object_proto)?;
    let mut current = result;
    while stack.last().is_some() {
        cursor.skip_ws();
        current = continue_container(
            cursor,
            &mut stack,
            current,
            gc_heap,
            external_visit,
            object_proto,
        )?;
    }
    Ok(current)
}

/// Read one value. If it's a primitive, return immediately. If
/// it's a container, push a builder frame and return a sentinel
/// `Undefined` — the driver picks up from `continue_container`.
fn read_step<'input>(
    cursor: &mut Cursor<'input>,
    stack: &mut Vec<Builder<'input>>,
    gc_heap: &mut otter_gc::GcHeap,
    external_visit: &mut RootSlotVisitor<'_>,
    object_proto: &std::cell::Cell<Value>,
) -> Result<Value, ParseError> {
    cursor.skip_ws();
    let b = cursor
        .peek()
        .ok_or_else(|| ParseError::at(cursor.pos, "unexpected end of input"))?;
    match b {
        b'{' => {
            cursor.pos += 1;
            if stack.len() >= MAX_NESTING_DEPTH {
                return Err(ParseError::at(cursor.pos, "JSON nesting too deep"));
            }
            if let Some(record) = flat::try_record(cursor, gc_heap) {
                return Ok(record);
            }
            stack.push(Builder::Object {
                entries: Vec::new(),
                pending_key: None,
                has_member: false,
            });
            // Object body might be empty: handle `{}` directly.
            cursor.skip_ws();
            if cursor.peek() == Some(b'}') {
                cursor.pos += 1;
                let frame = stack.pop().expect("just pushed");
                return finish_builder(frame, stack, cursor, gc_heap, external_visit, object_proto);
            }
            // Otherwise read the first key.
            let key = read_object_key(cursor, gc_heap, stack.as_slice(), external_visit)?;
            if let Some(Builder::Object { pending_key, .. }) = stack.last_mut() {
                *pending_key = Some(key);
            }
            cursor.skip_ws();
            cursor.expect(b':', "':' after object key")?;
            cursor.skip_ws();
            // Recurse into the value.
            read_step(cursor, stack, gc_heap, external_visit, object_proto)
        }
        b'[' => {
            cursor.pos += 1;
            if stack.len() >= MAX_NESTING_DEPTH {
                return Err(ParseError::at(cursor.pos, "JSON nesting too deep"));
            }
            stack.push(Builder::Array {
                elements: Vec::new(),
                has_member: false,
            });
            cursor.skip_ws();
            if cursor.peek() == Some(b']') {
                cursor.pos += 1;
                let frame = stack.pop().expect("just pushed");
                return finish_builder(frame, stack, cursor, gc_heap, external_visit, object_proto);
            }
            read_step(cursor, stack, gc_heap, external_visit, object_proto)
        }
        b'"' => Ok(Value::string(read_string(
            cursor,
            gc_heap,
            stack.as_slice(),
            external_visit,
        )?)),
        b't' => {
            consume_keyword(cursor, b"true")?;
            Ok(Value::boolean(true))
        }
        b'f' => {
            consume_keyword(cursor, b"false")?;
            Ok(Value::boolean(false))
        }
        b'n' => {
            consume_keyword(cursor, b"null")?;
            Ok(Value::null())
        }
        b'-' | b'0'..=b'9' => Ok(Value::number(read_number(cursor)?)),
        other => Err(ParseError::at(
            cursor.pos,
            format!("unexpected byte 0x{other:02x}"),
        )),
    }
}

/// After completing one value inside a compound, decide whether
/// we close the container or read the next member.
fn continue_container<'input>(
    cursor: &mut Cursor<'input>,
    stack: &mut Vec<Builder<'input>>,
    just_read: Value,
    gc_heap: &mut otter_gc::GcHeap,
    external_visit: &mut RootSlotVisitor<'_>,
    object_proto: &std::cell::Cell<Value>,
) -> Result<Value, ParseError> {
    let frame = stack.last_mut().expect("non-empty stack");
    match frame {
        Builder::Array {
            elements,
            has_member,
            ..
        } => {
            elements.push(just_read);
            *has_member = true;
            cursor.skip_ws();
            match cursor.peek() {
                Some(b',') => {
                    cursor.pos += 1;
                    cursor.skip_ws();
                    if matches!(cursor.peek(), Some(b']')) {
                        return Err(ParseError::at(cursor.pos, "trailing comma"));
                    }
                    read_step(cursor, stack, gc_heap, external_visit, object_proto)
                }
                Some(b']') => {
                    cursor.pos += 1;
                    let frame = stack.pop().expect("just had it");
                    finish_builder(frame, stack, cursor, gc_heap, external_visit, object_proto)
                }
                Some(other) => Err(ParseError::at(
                    cursor.pos,
                    format!("expected ',' or ']', found 0x{other:02x}"),
                )),
                None => Err(ParseError::at(cursor.pos, "unterminated array")),
            }
        }
        Builder::Object {
            entries,
            pending_key,
            has_member,
        } => {
            let key = pending_key
                .take()
                .expect("pending key set before reading value");
            entries.push((key, just_read));
            *has_member = true;
            cursor.skip_ws();
            match cursor.peek() {
                Some(b',') => {
                    cursor.pos += 1;
                    cursor.skip_ws();
                    if matches!(cursor.peek(), Some(b'}')) {
                        return Err(ParseError::at(cursor.pos, "trailing comma"));
                    }
                    let key = read_object_key(cursor, gc_heap, stack.as_slice(), external_visit)?;
                    if let Some(Builder::Object { pending_key, .. }) = stack.last_mut() {
                        *pending_key = Some(key);
                    }
                    cursor.skip_ws();
                    cursor.expect(b':', "':' after object key")?;
                    cursor.skip_ws();
                    read_step(cursor, stack, gc_heap, external_visit, object_proto)
                }
                Some(b'}') => {
                    cursor.pos += 1;
                    let frame = stack.pop().expect("just had it");
                    finish_builder(frame, stack, cursor, gc_heap, external_visit, object_proto)
                }
                Some(other) => Err(ParseError::at(
                    cursor.pos,
                    format!("expected ',' or '}}', found 0x{other:02x}"),
                )),
                None => Err(ParseError::at(cursor.pos, "unterminated object")),
            }
        }
    }
}

fn finish_builder<'input>(
    builder: Builder<'input>,
    stack: &[Builder<'_>],
    cursor: &mut Cursor<'input>,
    gc_heap: &mut otter_gc::GcHeap,
    external_visit: &mut RootSlotVisitor<'_>,
    object_proto: &std::cell::Cell<Value>,
) -> Result<Value, ParseError> {
    match builder {
        Builder::Array { mut elements, .. } => {
            let mut roots = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
                external_visit(visitor);
                trace_builder_stack(stack, visitor);
            };
            Ok(Value::array(crate::array::from_values_with_roots(
                gc_heap,
                &mut elements,
                otter_gc::SitePlacement::Young(0),
                &mut roots,
            )?))
        }
        Builder::Object { entries, .. } => {
            let mut roots = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
                external_visit(visitor);
                trace_builder_stack(stack, visitor);
                for (_, value) in &entries {
                    value.trace_value_slots(visitor);
                }
            };
            if let Some(value) = super::record::materialize(
                gc_heap,
                object_proto.get(),
                &entries,
                &mut cursor.last_layout,
                &mut cursor.record_transitions,
                &mut roots,
            )? {
                return Ok(value);
            }
            // The dictionary preserves duplicate-key updates and their first
            // insertion order. The realm prototype is fixed at allocation.
            let root = crate::object::root_for_prototype(
                gc_heap,
                object_proto.get().as_object(),
                crate::object::ShapeState::ORDINARY,
                &mut roots,
            )?;
            let mut obj = crate::object::alloc_object_with_roots(
                gc_heap,
                crate::object::shape_body::dictionary_of(root),
                &mut roots,
            )?;
            // Filling each property can grow the value slab — an allocation
            // that may collect. The object being
            // filled, the values not yet installed, and the enclosing builder
            // stack live only in Rust locals, so root them in place for the
            // duration (the object's `Gc` handle is `repr(transparent)` over its
            // compressed offset, so the collector rewrites `obj` through the slot
            // it is traced by — the same in-place rooting the interpreter frame
            // registers use across an allocating opcode).
            struct ObjectBuildRoots<'input> {
                obj: *mut crate::object::JsObject,
                entries: *const [(Cow<'input, str>, Value)],
                stack: *const [Builder<'input>],
            }
            impl otter_gc::ExtraRootSource for ObjectBuildRoots<'_> {
                fn visit_extra_roots(
                    &self,
                    _roots: otter_gc::RootSet,
                    visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc),
                ) {
                    // SAFETY: the source outlives its registration (popped below),
                    // and only the STW collector reads it, while the mutator is
                    // paused inside an allocation.
                    unsafe {
                        visitor(self.obj.cast::<otter_gc::raw::RawGc>());
                        for (_, value) in &*self.entries {
                            value.trace_value_slots(visitor);
                        }
                        trace_builder_stack(&*self.stack, visitor);
                    }
                }
            }
            let build_roots = ObjectBuildRoots {
                obj: &mut obj,
                entries: entries.as_slice(),
                stack,
            };
            let _build_roots_guard =
                gc_heap.register_extra_roots(otter_gc::ExtraRoots::new(&build_roots));
            for (k, v) in &entries {
                let accepted = crate::object::define_own_property_in_place(
                    &mut obj,
                    gc_heap,
                    k,
                    crate::object::PropertyDescriptor::data(*v, true, true, true),
                )?;
                assert!(
                    accepted,
                    "a fresh extensible JSON object accepts complete data fields"
                );
            }
            Ok(Value::object(obj))
        }
    }
}

fn trace_builder_stack(stack: &[Builder<'_>], visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)) {
    for builder in stack {
        match builder {
            Builder::Array { elements, .. } => {
                for value in elements {
                    value.trace_value_slots(visitor);
                }
            }
            Builder::Object { entries, .. } => {
                for (_, value) in entries {
                    value.trace_value_slots(visitor);
                }
            }
        }
    }
}

fn consume_keyword(cursor: &mut Cursor<'_>, keyword: &[u8]) -> Result<(), ParseError> {
    let start = cursor.pos;
    let end = start + keyword.len();
    if end > cursor.text.as_bytes().len() || &cursor.text.as_bytes()[start..end] != keyword {
        return Err(ParseError::at(start, "invalid literal"));
    }
    cursor.pos = end;
    Ok(())
}

fn read_object_key<'input>(
    cursor: &mut Cursor<'input>,
    heap: &mut otter_gc::GcHeap,
    stack: &[Builder<'_>],
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<Cow<'input, str>, ParseError> {
    if cursor.peek() != Some(b'"') {
        return Err(ParseError::at(
            cursor.pos,
            "expected '\"' starting object key",
        ));
    }
    // The parser owns this input borrow until materialization. A cached
    // shape transition can use the key without allocating a spelling.
    let key_start = cursor.pos + 1;
    let next = super::scan::find_first_escape_pub(cursor.text.as_bytes(), key_start);
    if next < cursor.text.as_bytes().len() && cursor.text.as_bytes()[next] == b'"' {
        // Both boundaries follow or precede an ASCII quote in validated UTF-8.
        let text = &cursor.text[key_start..next];
        cursor.pos = next + 1;
        return Ok(Cow::Borrowed(text));
    }
    // Escape / control / unterminated: defer to the full string reader,
    // which decodes escapes (and reports the precise error) identically.
    let s = read_string(cursor, heap, stack, external_visit)?;
    Ok(Cow::Owned(s.to_key_spelling(heap)))
}

/// Strict number parser. Accepts the JSON subset of JS numeric
/// syntax: optional `-`, integer part (no leading zero unless the
/// integer is a single zero), optional fraction, optional
/// exponent. NaN / Infinity / hex / bin / leading `+` are not
/// accepted. Overflow → `f64::INFINITY` (matches `parseFloat`).
fn read_number(cursor: &mut Cursor<'_>) -> Result<NumberValue, ParseError> {
    let start = cursor.pos;
    let negative = cursor.peek() == Some(b'-');
    if negative {
        cursor.pos += 1;
    }
    let int_start = cursor.pos;
    let mut magnitude = 0u64;
    match cursor.peek() {
        Some(b'0') => {
            cursor.pos += 1;
            // Zero must not be followed by another digit.
            if let Some(b'0'..=b'9') = cursor.peek() {
                return Err(ParseError::at(cursor.pos, "leading zero is not allowed"));
            }
        }
        Some(b'1'..=b'9') => {
            while let Some(digit @ b'0'..=b'9') = cursor.peek() {
                magnitude = magnitude
                    .wrapping_mul(10)
                    .wrapping_add(u64::from(digit - b'0'));
                cursor.pos += 1;
            }
        }
        _ => return Err(ParseError::at(cursor.pos, "expected digit")),
    }
    let integer_digits = cursor.pos - int_start;

    let mut fraction_digits = 0;
    if cursor.peek() == Some(b'.') {
        cursor.pos += 1;
        let fraction_start = cursor.pos;
        if !matches!(cursor.peek(), Some(b'0'..=b'9')) {
            return Err(ParseError::at(
                cursor.pos,
                "expected digit after decimal point",
            ));
        }
        while let Some(digit @ b'0'..=b'9') = cursor.peek() {
            magnitude = magnitude
                .wrapping_mul(10)
                .wrapping_add(u64::from(digit - b'0'));
            cursor.pos += 1;
        }
        fraction_digits = cursor.pos - fraction_start;
    }
    let mut has_exponent = false;
    if matches!(cursor.peek(), Some(b'e' | b'E')) {
        cursor.pos += 1;
        has_exponent = true;
        if matches!(cursor.peek(), Some(b'+' | b'-')) {
            cursor.pos += 1;
        }
        if !matches!(cursor.peek(), Some(b'0'..=b'9')) {
            return Err(ParseError::at(cursor.pos, "expected digit after exponent"));
        }
        while let Some(b'0'..=b'9') = cursor.peek() {
            cursor.pos += 1;
        }
    }

    // Up to 15 decimal digits and their decimal scale are both exactly
    // representable in binary64. Division rounds once to the specified
    // JSON Number, including negative zero. Longer decimals and exponents
    // use the full correctly rounded conversion.
    if !has_exponent && integer_digits + fraction_digits <= 15 {
        const POW10: [f64; 16] = [
            1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
        ];
        let value = magnitude as f64 / POW10[fraction_digits];
        return Ok(NumberValue::from_f64(if negative { -value } else { value }));
    }
    let text = &cursor.text[start..cursor.pos];
    let f: f64 = text
        .parse()
        .map_err(|_| ParseError::at(start, "invalid number"))?;
    Ok(NumberValue::from_f64(f))
}

/// Read a JSON string. Hot path for ASCII-only payloads bulk-skips
/// clean spans via [`super::scan::find_first_escape`] (8 bytes per
/// iteration) and only inspects bytes that are `"`, `\\`, or
/// control characters. Unicode escapes (`\uXXXX`) and surrogate
/// pairs fall back to a WTF-16 builder.
///
/// Spec: <https://tc39.es/ecma262/#sec-json.parse> §25.5.1
fn read_string(
    cursor: &mut Cursor<'_>,
    heap: &mut otter_gc::GcHeap,
    stack: &[Builder<'_>],
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<JsString, ParseError> {
    debug_assert_eq!(cursor.peek(), Some(b'"'));
    cursor.pos += 1;
    let start = cursor.pos;
    // SWAR scan over the input until we hit a special byte or end.
    let next = super::scan::find_first_escape_pub(cursor.text.as_bytes(), cursor.pos);
    cursor.pos = next;
    if cursor.pos >= cursor.text.as_bytes().len() {
        return Err(ParseError::at(cursor.pos, "unterminated string"));
    }
    let b = cursor.text.as_bytes()[cursor.pos];
    if b == b'"' {
        let text = &cursor.text[start..cursor.pos];
        cursor.pos += 1;
        // The string body allocation can collect, so the in-progress builder
        // stack (partially built arrays / objects whose parsed children live
        // only in Rust-side `Vec`s until the container closes) must be exposed
        // as roots, or a moving GC leaves the finished container with dangling
        // element / property pointers.
        let mut roots = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
            external_visit(visitor);
            trace_builder_stack(stack, visitor);
        };
        // The source and both ASCII delimiters already establish valid UTF-8.
        return JsString::from_str_with_roots(text, heap, &mut roots).map_err(ParseError::from);
    }
    if b < 0x20 {
        return Err(ParseError::at(cursor.pos, "control character in string"));
    }
    debug_assert_eq!(b, b'\\');
    // Slow path: fall back to a WTF-16 builder seeded with the
    // already-consumed prefix.
    read_string_with_escapes(cursor, start, heap, stack, external_visit)
}

fn read_string_with_escapes(
    cursor: &mut Cursor<'_>,
    plain_start: usize,
    heap: &mut otter_gc::GcHeap,
    stack: &[Builder<'_>],
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<JsString, ParseError> {
    // Lift the plain prefix into a UTF-16 buffer. It holds no quote,
    // backslash or control character, but it may hold any other
    // character, so it is decoded as the UTF-8 it is: a byte-per-unit
    // cast turned `— \u003c` into `â\u{80}\u{94} <`.
    let prefix = &cursor.text[plain_start..cursor.pos];
    let mut buf: Vec<u16> = prefix.encode_utf16().collect();

    while let Some(b) = cursor.peek() {
        match b {
            b'"' => {
                cursor.pos += 1;
                let mut roots = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
                    external_visit(visitor);
                    trace_builder_stack(stack, visitor);
                };
                return JsString::from_utf16_units_with_roots(&buf, heap, &mut roots)
                    .map_err(ParseError::from);
            }
            b'\\' => {
                cursor.pos += 1;
                let esc = cursor
                    .peek()
                    .ok_or_else(|| ParseError::at(cursor.pos, "unterminated escape"))?;
                cursor.pos += 1;
                match esc {
                    b'"' => buf.push(b'"' as u16),
                    b'\\' => buf.push(b'\\' as u16),
                    b'/' => buf.push(b'/' as u16),
                    b'b' => buf.push(0x08),
                    b'f' => buf.push(0x0C),
                    b'n' => buf.push(b'\n' as u16),
                    b'r' => buf.push(b'\r' as u16),
                    b't' => buf.push(b'\t' as u16),
                    b'u' => {
                        let unit = read_hex_escape(cursor)?;
                        buf.push(unit);
                    }
                    other => {
                        return Err(ParseError::at(
                            cursor.pos - 1,
                            format!("invalid escape '\\{}'", other as char),
                        ));
                    }
                }
            }
            0x00..=0x1F => {
                return Err(ParseError::at(cursor.pos, "control character in string"));
            }
            _ => {
                // Advance to the next ASCII delimiter in one pass. The span
                // starts at a character boundary and contains complete scalars.
                let end = super::scan::find_first_escape(cursor.text.as_bytes(), cursor.pos);
                buf.extend(cursor.text[cursor.pos..end].encode_utf16());
                cursor.pos = end;
            }
        }
    }
    Err(ParseError::at(cursor.pos, "unterminated string"))
}

fn read_hex_escape(cursor: &mut Cursor<'_>) -> Result<u16, ParseError> {
    let start = cursor.pos;
    if cursor.text.as_bytes().len() < start + 4 {
        return Err(ParseError::at(start, "incomplete \\u escape"));
    }
    let mut value: u16 = 0;
    for i in 0..4 {
        let b = cursor.text.as_bytes()[start + i];
        let nibble = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => {
                return Err(ParseError::at(start + i, "invalid hex digit in \\u escape"));
            }
        };
        value = (value << 4) | u16::from(nibble);
    }
    cursor.pos += 4;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(s: &str) -> Result<Value, ParseError> {
        let mut gc_heap = crate::object::fixture_heap();
        parse(s, &mut gc_heap)
    }

    fn parse_str_with_heap(s: &str, gc_heap: &mut otter_gc::GcHeap) -> Result<Value, ParseError> {
        parse(s, gc_heap)
    }

    #[test]
    fn parses_primitives() {
        let mut gc_heap = crate::object::fixture_heap();
        assert!(parse_str_with_heap("null", &mut gc_heap).unwrap().is_null());
        assert_eq!(
            parse_str_with_heap("true", &mut gc_heap)
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        assert_eq!(
            parse_str_with_heap("false", &mut gc_heap)
                .unwrap()
                .as_boolean(),
            Some(false)
        );
        assert_eq!(
            parse_str_with_heap("42", &mut gc_heap)
                .unwrap()
                .display_string(&gc_heap),
            "42"
        );
        assert_eq!(
            parse_str_with_heap("-3.14", &mut gc_heap)
                .unwrap()
                .display_string(&gc_heap),
            "-3.14"
        );
        assert_eq!(
            parse_str_with_heap("1e2", &mut gc_heap)
                .unwrap()
                .display_string(&gc_heap),
            "100"
        );
    }

    #[test]
    fn parses_strings_with_escapes() {
        let mut gc_heap = crate::object::fixture_heap();
        let v = parse_str_with_heap("\"a\\nb\\\\c\\\"d\"", &mut gc_heap).unwrap();
        assert_eq!(v.display_string(&gc_heap), "a\nb\\c\"d");
    }

    #[test]
    fn parses_unicode_escape_and_surrogate_pair() {
        let mut gc_heap = crate::object::fixture_heap();
        // U+0041 'A' encoded as A.
        let v = parse_str_with_heap("\"\\u0041\"", &mut gc_heap).unwrap();
        assert_eq!(v.display_string(&gc_heap), "A");
        // Surrogate pair → U+10000 '𐀀'.
        let v = parse_str_with_heap("\"\\uD800\\uDC00\"", &mut gc_heap).unwrap();
        let s = v.as_string(&gc_heap).expect("string");
        assert_eq!(s.to_utf16_vec(&gc_heap), vec![0xD800, 0xDC00]);
    }

    #[test]
    fn parses_array_and_object() {
        let mut gc_heap = crate::object::fixture_heap();
        let v = parse_str_with_heap("{\"x\":[1,2,3]}", &mut gc_heap).unwrap();
        let obj = v.as_object().expect("object");
        let arr = crate::object::get(obj, &gc_heap, "x")
            .and_then(|v| v.as_array())
            .expect("array");
        assert_eq!(crate::array::len(arr, &gc_heap), 3);
        assert_eq!(
            crate::array::get(arr, &gc_heap, 2).display_string(&gc_heap),
            "3"
        );
    }

    #[test]
    fn rejects_trailing_comma() {
        assert!(parse_str("[1,2,]").is_err());
        assert!(parse_str("{\"a\":1,}").is_err());
    }

    #[test]
    fn rejects_leading_zero_and_plus() {
        assert!(parse_str("01").is_err());
        assert!(parse_str("+1").is_err());
    }

    #[test]
    fn rejects_nan_and_undefined() {
        assert!(parse_str("NaN").is_err());
        assert!(parse_str("undefined").is_err());
        assert!(parse_str("Infinity").is_err());
    }

    #[test]
    fn rejects_unterminated() {
        assert!(parse_str("[1, 2").is_err());
        assert!(parse_str("\"abc").is_err());
    }

    #[test]
    fn nested_object_round_trip() {
        let mut gc_heap = crate::object::fixture_heap();
        let v = parse_str_with_heap("{\"a\":{\"b\":{\"c\":42}}}", &mut gc_heap).unwrap();
        let o = v.as_object().expect("object");
        let o2 = crate::object::get(o, &gc_heap, "a")
            .and_then(|v| v.as_object())
            .expect("a");
        let o3 = crate::object::get(o2, &gc_heap, "b")
            .and_then(|v| v.as_object())
            .expect("b");
        assert_eq!(
            crate::object::get(o3, &gc_heap, "c")
                .unwrap()
                .display_string(&gc_heap),
            "42"
        );
    }
}
