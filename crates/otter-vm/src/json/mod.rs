//! `JSON` namespace — hand-rolled `stringify` and `parse`.
//!
//! The byte-cursor parser and serializers own their buffers and
//! preserve deterministic property order. Native entry points run observable
//! coercion, reviver, replacer and accessor work through the live VM context.
//!
//! # Contents
//! - [`JSON_SPEC`] — static namespace spec used by bootstrap.
//! - The parser records original values and borrowed spans only for revivers.
//! - Native parse/stringify/rawJSON entries and their canonical error projection.
//! - [`stringify`] / [`parse`] — public entry points.
//! - [`stringify_with_options`] — programmable `space` + `replacer`.
//! - [`JsonError`] / [`ParseError`] — typed syntax and allocation failures.
//!
//! # Invariants
//! - Parsing, revival and heap-only serialization use explicit stacks.
//!   Live serialization bounds recursive descent at `MAX_NESTING_DEPTH`.
//! - A reviver can insert arbitrarily deep values. Its traversal enforces
//!   the same depth limit independently of the input parser.
//! - **Cycle detection.** Revisiting an active node raises `JsonError::Cyclic`.
//!   The heap-only serializer compares handles in its frame stack.
//! - **Deterministic key order.** Object properties enumerate in
//!   shape insertion order (`JsObject::borrow_props`).
//! - Non-finite numbers stringify as null and negative zero as zero.
//! - Allocator refusals retain their original typed cause and project to native
//!   OutOfMemory; only malformed input projects to SyntaxError. Reviver
//!   failures use the single canonical VM-to-native completion projection.
//! - **BigInt → `TypeError`-equivalent** ([`JsonError::BigInt`]).
//! - **Strict parse.** Trailing commas, comments, single quotes,
//!   leading zeros, leading `+`, NaN/Infinity literals — all
//!   rejected. The parser walks `&[u8]` for the ASCII fast path
//!   and falls back to WTF-16 unescape only inside string literals.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-json-object>

#![forbid(unsafe_code)]

mod output;
mod parse;
mod record;
mod revive;
pub mod scan;
mod serialize;
mod serialize_keys;
pub(crate) use serialize_keys::MemberCache;
mod stringify;

use crate::ValueWindow;
pub use parse::{ParseError, parse};
pub use stringify::{StringifyOptions, stringify, stringify_with_options};

use crate::{NativeCtx, NativeError, Value};

otter_macros::holt! {
    name = "JSON",
    feature = CORE,
    methods = {
        "parse"     / 2 => native_parse,
        "stringify" / 3 => native_stringify,
        "rawJSON"   / 1 => native_raw_json,
        "isRawJSON" / 1 => native_is_raw_json,
    },
}

/// Maximum active containers for parsing, revival and serialization.
pub const MAX_NESTING_DEPTH: usize = 1024;

/// JSON syntax, serialization and allocation failures.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum JsonError {
    /// Cycle detected while serialising.
    #[error("JSON.stringify cannot serialize cyclic structures.")]
    Cyclic,
    /// Nesting exceeded [`MAX_NESTING_DEPTH`].
    #[error("JSON nesting exceeded {limit} levels.")]
    TooDeep {
        /// Configured cap.
        limit: usize,
    },
    /// `BigInt` cannot be serialised per spec §25.5.2.4.
    #[error("JSON.stringify cannot serialize BigInt values.")]
    BigInt,
    /// Original collector allocation failure during parse or stringify.
    #[error(transparent)]
    OutOfMemory(#[from] otter_gc::OutOfMemory),
    /// Strict-mode parse failure.
    #[error("JSON.parse: {message} at byte {position}")]
    ParseFailed {
        /// Diagnostic body.
        message: String,
        /// 0-based byte offset.
        position: usize,
    },
}

impl From<ParseError> for JsonError {
    fn from(err: ParseError) -> Self {
        match err {
            ParseError::Syntax { message, position } => Self::ParseFailed { message, position },
            ParseError::OutOfMemory(error) => Self::OutOfMemory(error),
        }
    }
}

fn native_json_error(error: JsonError, name: &'static str) -> NativeError {
    match error {
        JsonError::ParseFailed { message, position } => NativeError::SyntaxError {
            name,
            reason: format!("JSON Parse error: {message} at byte {position}"),
        },
        JsonError::OutOfMemory(error) => NativeError::OutOfMemory {
            name,
            requested_bytes: error.requested_bytes(),
            heap_limit_bytes: error.heap_limit_bytes(),
        },
        error @ (JsonError::Cyclic | JsonError::TooDeep { .. } | JsonError::BigInt) => {
            NativeError::TypeError {
                name,
                reason: error.to_string(),
            }
        }
    }
}

fn native_parse(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let context = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    ctx.with_turn_parts(|vm, stack| {
        vm.with_handle_scope(|vm, scope| {
            let reviver = vm.scoped_value(scope, args.argument(1));
            let text = crate::coerce::to_js_string_or_throw(vm, stack, context, &args.argument(0))
                .map_err(|error| error.into_native(vm, "parse"))?;
            let source = text.to_lossy_string(vm.gc_heap());
            let prototype = vm.object_prototype_object_opt().map(Value::object);
            let callable = vm.is_callable_runtime(&vm.escape_scoped(reviver));
            let (value, node) = parse::parse_with_prototype(
                &source,
                &mut vm.gc_heap,
                prototype,
                callable.then_some((&mut vm.handle_arena, scope)),
            )
            .map_err(|error| native_json_error(error.into(), "parse"))?;
            let Some(node) = node else {
                return Ok(value);
            };
            vm.json_internalize_root(stack, context, reviver, &node)
                .map_err(|error| error.into_native(vm, "parse"))
        })
    })
}

/// §25.5.3 `JSON.rawJSON(text)`.
fn native_raw_json(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let value = args.argument(0);
    let context = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    let json_string = ctx.with_turn_parts(|vm, stack| {
        crate::coerce::to_js_string_or_throw(vm, stack, context, &value)
            .map_err(|error| error.into_native(vm, "rawJSON"))
    })?;
    let text = json_string.to_lossy_string(ctx.heap());

    // §25.5.3 step 2 — reject empty input or leading/trailing JSON
    // whitespace.
    let bytes = text.as_bytes();
    let bad_edge = bytes.is_empty()
        || matches!(bytes.first(), Some(0x09 | 0x0A | 0x0D | 0x20))
        || matches!(bytes.last(), Some(0x09 | 0x0A | 0x0D | 0x20));
    if bad_edge {
        return Err(NativeError::SyntaxError {
            name: "rawJSON",
            reason: "invalid rawJSON text".to_string(),
        });
    }

    ctx.scope(|mut scope| {
        let raw_value = scope.value(Value::string(json_string));

        // §25.5.3 steps 3–4 — must be a valid JSON primitive (not an
        // object or array). `raw_value` remains rooted while parsing allocates.
        match parse::parse(&text, scope.context().heap_mut()) {
            Ok(parsed) if parsed.as_object().is_some() || parsed.as_array().is_some() => {
                return Err(NativeError::SyntaxError {
                    name: "rawJSON",
                    reason: "rawJSON text must be a primitive JSON value".to_string(),
                });
            }
            Ok(_) => {}
            Err(err) => return Err(native_json_error(err.into(), "rawJSON")),
        }

        // §25.5.3 steps 5–7 — null-proto object, own "rawJSON" data
        // property, [[IsRawJSON]] slot, then frozen.
        let obj = scope.bare_object()?;
        scope.define(
            obj,
            "rawJSON",
            raw_value,
            crate::object::PropertyFlags::data_default(),
        )?;
        let obj_value = scope.raw(obj);
        let mut obj_handle = obj_value.as_object().expect("bare object handle");
        crate::object::set_is_raw_json(&mut obj_handle, scope.context().heap_mut(), true)?;
        scope.freeze(obj)?;
        Ok(scope.finish(obj))
    })
}

/// §25.5.4 `JSON.isRawJSON(O)`.
fn native_is_raw_json(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let is_raw = args
        .first()
        .and_then(|v| v.as_object())
        .is_some_and(|obj| crate::object::is_raw_json(obj, ctx.heap()));
    Ok(Value::boolean(is_raw))
}

fn native_stringify(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    // §25.5.2.1 — the full algorithm needs a live execution context so
    // `toJSON`, the replacer, and accessor `[[Get]]` are observable.
    let context = ctx.context_ref().ok_or(NativeError::InvalidOperand)?;
    ctx.with_turn_parts(|vm, stack| vm.json_stringify_spec(stack, context, args))
        .map_err(|error| error.into_native(ctx.interp_mut(), "stringify"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(v: i32) -> Value {
        Value::number_i32(v)
    }

    fn make_heap() -> otter_gc::GcHeap {
        crate::object::fixture_heap()
    }

    #[test]
    fn stringify_primitives() {
        let heap = make_heap();
        assert_eq!(stringify(&Value::null(), &heap).unwrap().unwrap(), "null");
        assert_eq!(
            stringify(&Value::boolean(true), &heap).unwrap().unwrap(),
            "true"
        );
        assert_eq!(stringify(&n(42), &heap).unwrap().unwrap(), "42");
        // Undefined → omitted (returns None).
        assert!(stringify(&Value::undefined(), &heap).unwrap().is_none());
    }

    #[test]
    fn stringify_nan_and_infinity_become_null() {
        let heap = make_heap();
        let nan = Value::number_f64(f64::NAN);
        let inf = Value::number_f64(f64::INFINITY);
        assert_eq!(stringify(&nan, &heap).unwrap().unwrap(), "null");
        assert_eq!(stringify(&inf, &heap).unwrap().unwrap(), "null");
    }

    #[test]
    fn stringify_object_preserves_insertion_order() {
        let mut heap = make_heap();
        let mut obj = crate::object::alloc_object_old_for_fixture(&mut heap).unwrap();
        assert!(
            crate::object::define_own_property_in_place(
                &mut obj,
                &mut heap,
                "b",
                crate::object::PropertyDescriptor::data(n(1), true, true, true)
            )
            .expect("fixture property allocation")
        );
        assert!(
            crate::object::define_own_property_in_place(
                &mut obj,
                &mut heap,
                "a",
                crate::object::PropertyDescriptor::data(n(2), true, true, true)
            )
            .expect("fixture property allocation")
        );
        let s = stringify(&Value::object(obj), &heap).unwrap().unwrap();
        assert_eq!(s, "{\"b\":1,\"a\":2}");
    }

    #[test]
    fn stringify_rejects_bigint() {
        let mut heap = make_heap();
        let bi = Value::big_int(
            crate::bigint::BigIntValue::from_decimal(&mut heap, "1")
                .unwrap()
                .unwrap(),
        );
        assert!(matches!(stringify(&bi, &heap), Err(JsonError::BigInt)));
    }

    #[test]
    fn stringify_normalizes_parsed_array_elements() {
        let mut heap = make_heap();
        let parsed = parse(r#"[ 1e0, -0, 1e400, "\u0061" ]"#, &mut heap).unwrap();
        let s = stringify(&parsed, &heap).unwrap().unwrap();
        assert_eq!(s, r#"[1,0,null,"a"]"#);
    }

    #[test]
    fn stringify_reads_updated_array_elements() {
        let mut heap = make_heap();
        let Some(arr) = parse("[1,2,3]", &mut heap).unwrap().as_array() else {
            panic!("parsed value should be an array")
        };
        crate::array::set(arr, &mut heap, 0, Value::number_i32(99)).unwrap();
        let s = stringify(&Value::array(arr), &heap).unwrap().unwrap();
        assert_eq!(s, "[99,2,3]");
    }

    #[test]
    fn stringify_indents_parsed_arrays() {
        let mut heap = make_heap();
        let parsed = parse("[1,2,3]", &mut heap).unwrap();
        let opts = StringifyOptions::from_space(&Value::number_i32(2)).unwrap();
        let s = stringify_with_options(&parsed, &opts, &heap)
            .unwrap()
            .unwrap();
        assert_eq!(s, "[\n  1,\n  2,\n  3\n]");
    }

    #[test]
    fn parse_round_trip() {
        let mut heap = make_heap();
        let v = parse("{\"x\":[1,2,3]}", &mut heap).unwrap();
        if let Some(o) = v.as_object() {
            if let Some(arr) = crate::object::get(o, &heap, "x").and_then(|v| v.as_array()) {
                assert_eq!(crate::array::len(arr, &heap), 3);
                assert_eq!(crate::array::get(arr, &heap, 1).display_string(&heap), "2");
            } else {
                panic!("expected x: array");
            }
        } else {
            panic!("expected object");
        }
    }

    #[test]
    fn error_messages_are_specific() {
        // A repeated ancestor is cyclic.
        let mut heap = make_heap();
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
        assert_eq!(
            err.to_string(),
            "JSON.stringify cannot serialize cyclic structures.",
        );

        // BigInt.
        let bi = Value::big_int(
            crate::bigint::BigIntValue::from_decimal(&mut heap, "1")
                .unwrap()
                .unwrap(),
        );
        let err = stringify(&bi, &heap).unwrap_err();
        assert_eq!(
            err.to_string(),
            "JSON.stringify cannot serialize BigInt values.",
        );

        // Parse with byte position.
        let mut gc_heap = make_heap();
        let err = parse("[1, 2,]", &mut gc_heap).unwrap_err();
        assert!(matches!(err, ParseError::Syntax { position: 6, message }
            if message == "trailing comma"));
    }
}

#[cfg(test)]
mod allocation_error_tests;

#[cfg(test)]
mod reviver_error_tests;
