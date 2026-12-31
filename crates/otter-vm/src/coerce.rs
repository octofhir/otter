//! Spec-aware operand coercion helpers.
//!
//! Builtins use the shared primitive conversion protocol before applying
//! their own string, number and BigInt rules.
//!
//! # Contents
//! - [`Interpreter::evaluate_to_primitive`] — §7.1.1 `ToPrimitive(input, hint)`.
//! - [`to_string_or_throw`] — §7.1.17 `ToString(argument)` returning
//!   the lossy Rust `String` (every caller pushes it through
//!   `JsString::from_str` anyway, so the boxed step happens at the
//!   call site once the appropriate `StringHeap` is in scope).
//! - [`to_js_string_or_throw`] — §7.1.17 `ToString(argument)` returning
//!   a [`crate::string::JsString`] without losing WTF-16 code units when
//!   the primitive result is already a JavaScript string.
//! - [`to_number_or_throw`] — §7.1.4 `ToNumber(argument)`.
//! - [`to_numeric_or_throw`] — §7.1.3 `ToNumeric(value)`.
//! - [`to_index_or_throw`] — §7.1.22 `ToIndex(value)`.
//!
//! # Invariants
//! - Symbol operands surface as `VmError::TypeError` per §7.1.17
//!   step 2 / §7.1.4 step 2 / §7.1.22 step 2 — exactly the spec
//!   error class so callers do not have to remap.
//! - BigInt operands going through `ToNumber` raise `TypeError`
//!   (§7.1.4 step 4). Number-constructor callers that need the
//!   `Number(bigint)` exception path of §21.1.1.1 step 5 handle
//!   the BigInt case before invoking these helpers.
//! - Object operands re-enter `Interpreter::evaluate_to_primitive`
//!   so `@@toPrimitive` / `valueOf` / `toString` overrides fire
//!   exactly once.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-toprimitive>
//! - <https://tc39.es/ecma262/#sec-tostring>
//! - <https://tc39.es/ecma262/#sec-tonumber>
//! - <https://tc39.es/ecma262/#sec-toindex>

use crate::abstract_ops::{self, ToPrimitiveHint};
use crate::bigint::{BigIntValue, ParsedInteger};
use crate::native_abi::CommittedValueError;
use crate::number::NumberValue;
use crate::string::JsString;
use crate::{ActivationStack, ExecutionContext, Interpreter, Value, VmError};

impl Interpreter {
    /// §7.1.5 `ToIntegerOrInfinity` applied to an optional argument
    /// (missing / `undefined` → `0`). Re-enters user `@@toPrimitive`
    /// / `valueOf` via `coerce_to_number` and raises TypeError for
    /// Symbol / BigInt operands.
    pub(crate) fn integer_or_infinity_for_arg(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        arg: Option<&Value>,
    ) -> Result<f64, CommittedValueError> {
        let n = match arg {
            None => return Ok(0.0),
            Some(v) if v.is_undefined() => return Ok(0.0),
            Some(v) => self.coerce_to_number(stack, context, v)?.as_f64(),
        };
        if n.is_nan() {
            Ok(0.0)
        } else if n.is_infinite() {
            Ok(n)
        } else {
            Ok(n.trunc())
        }
    }

    /// §7.1.17 ToString shortcut — see [`to_string_or_throw`].
    pub(crate) fn coerce_to_string(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        input: &Value,
    ) -> Result<String, CommittedValueError> {
        to_string_or_throw(self, stack, context, input)
    }

    /// §7.1.4 ToNumber shortcut — see [`to_number_or_throw`].
    pub(crate) fn coerce_to_number(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        input: &Value,
    ) -> Result<NumberValue, CommittedValueError> {
        to_number_or_throw(self, stack, context, input)
    }

    /// §21.1.1.1 `Number(value)` coercion (BigInt → f64, Symbol →
    /// TypeError, Object → ToPrimitive(number) ladder).
    pub(crate) fn number_for_number_ctor(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        input: &Value,
    ) -> Result<NumberValue, CommittedValueError> {
        to_number_for_number_ctor(self, stack, context, input)
    }
}

/// §7.1.17 `ToString(argument)`. Symbol operands surface as
/// `VmError::TypeError`; non-primitive operands flow through
/// `ToPrimitive(argument, "string")` first.
///
/// The returned `String` is the lossy Rust rendering — callers that
/// need a [`crate::JsString`] should call `JsString::from_str(&s,
/// string_heap)` after this returns, with the appropriate
/// `StringHeap` in scope.
pub(crate) fn to_string_or_throw(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    input: &Value,
) -> Result<String, CommittedValueError> {
    let primitive = interp.evaluate_to_primitive(stack, context, input, ToPrimitiveHint::String)?;
    primitive_to_string_lossy(interp, &primitive).map_err(CommittedValueError::JavaScript)
}

/// §7.1.17 `ToString` restricted to primitive operands — the re-entry-free
/// tail of [`to_string_or_throw`]. Symbol operands surface as
/// `VmError::TypeError`; the returned `String` is the lossy Rust rendering
/// (lone surrogates become U+FFFD).
pub(crate) fn primitive_to_string_lossy(
    interp: &Interpreter,
    primitive: &Value,
) -> Result<String, VmError> {
    if primitive.is_symbol() {
        return Err(
            interp.err_type(("Cannot convert a Symbol value to a string".to_string()).into())
        );
    }
    if let Some(s) = primitive.as_string(&interp.gc_heap) {
        return Ok(s.to_lossy_string(&interp.gc_heap));
    }
    if primitive.is_undefined() {
        return Ok("undefined".to_string());
    }
    if primitive.is_null() {
        return Ok("null".to_string());
    }
    if let Some(b) = primitive.as_boolean() {
        return Ok(if b { "true" } else { "false" }.to_string());
    }
    if let Some(n) = primitive.as_number() {
        return Ok(n.to_display_string());
    }
    if let Some(b) = primitive.as_big_int() {
        return Ok(b.to_decimal_string(&interp.gc_heap));
    }
    Ok(primitive.display_string(&interp.gc_heap))
}

/// §7.1.17 `ToString` returning WTF-16 code units (lone surrogates
/// preserved). Non-primitive operands require the execution context for
/// the `ToPrimitive` re-entry; a context-free call on an object reports
/// a TypeError instead of guessing.
pub(crate) fn to_js_string_units(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: Option<&ExecutionContext>,
    input: &Value,
) -> Result<Vec<u16>, CommittedValueError> {
    let primitive = if abstract_ops::is_primitive(input) {
        *input
    } else if let Some(context) = context {
        interp.evaluate_to_primitive(stack, context, input, ToPrimitiveHint::String)?
    } else {
        return Err(CommittedValueError::JavaScript(interp.err_type(
            ("cannot coerce an object to a string without an execution context".to_string()).into(),
        )));
    };
    if primitive.is_symbol() {
        return Err(CommittedValueError::JavaScript(interp.err_type(
            ("Cannot convert a Symbol value to a string".to_string()).into(),
        )));
    }
    if let Some(s) = primitive.as_string(&interp.gc_heap) {
        return Ok(s.with_utf16(&interp.gc_heap, <[u16]>::to_vec));
    }
    let rendered =
        primitive_to_string_lossy(interp, &primitive).map_err(CommittedValueError::JavaScript)?;
    Ok(rendered.encode_utf16().collect())
}

/// §7.1.17 `ToString(argument)` returning a GC-backed JavaScript
/// string. Unlike [`to_string_or_throw`], this preserves WTF-16 code
/// units when the primitive result is already a string, including lone
/// surrogates.
pub(crate) fn to_js_string_or_throw(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    input: &Value,
) -> Result<JsString, CommittedValueError> {
    let primitive = interp.evaluate_to_primitive(stack, context, input, ToPrimitiveHint::String)?;
    if primitive.is_symbol() {
        return Err(CommittedValueError::JavaScript(interp.err_type(
            ("Cannot convert a Symbol value to a string".to_string()).into(),
        )));
    }
    crate::conversion::to_js_string_primitive(&primitive, &mut interp.gc_heap)
        .map_err(CommittedValueError::JavaScript)
}

/// §7.1.4 `ToNumber(argument)`. Symbol and BigInt operands surface
/// as `VmError::TypeError`; non-primitive operands flow through
/// `ToPrimitive(argument, "number")` first.
pub(crate) fn to_number_or_throw(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    input: &Value,
) -> Result<NumberValue, CommittedValueError> {
    let primitive = interp.evaluate_to_primitive(stack, context, input, ToPrimitiveHint::Number)?;
    primitive_to_number(interp, &primitive).map_err(CommittedValueError::JavaScript)
}

/// §7.1.3 `ToNumeric(value)`: a Number or BigInt value. Objects flow
/// through `ToPrimitive(value, "number")` first; Symbol raises TypeError.
pub(crate) fn to_numeric_or_throw(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    input: &Value,
) -> Result<Value, CommittedValueError> {
    if input.is_number() || input.is_big_int() {
        return Ok(*input);
    }
    let primitive = interp.evaluate_to_primitive(stack, context, input, ToPrimitiveHint::Number)?;
    if primitive.is_number() || primitive.is_big_int() {
        return Ok(primitive);
    }
    primitive_to_number(interp, &primitive)
        .map(Value::number)
        .map_err(CommittedValueError::JavaScript)
}

/// §7.1.4 `ToNumber` restricted to primitive operands — the
/// re-entry-free tail of [`to_number_or_throw`]. Symbol and BigInt
/// operands surface as `VmError::TypeError`.
pub(crate) fn primitive_to_number(
    interp: &Interpreter,
    primitive: &Value,
) -> Result<NumberValue, VmError> {
    if primitive.is_symbol() {
        return Err(
            interp.err_type(("Cannot convert a Symbol value to a number".to_string()).into())
        );
    }
    if primitive.is_big_int() {
        return Err(
            interp.err_type(("Cannot convert a BigInt value to a number".to_string()).into())
        );
    }
    Ok(NumberValue::from_f64(
        crate::number::parse::to_number_value(primitive, &interp.gc_heap),
    ))
}

/// §7.1.4 variant used by the `Number(value)` constructor — diverges
/// from generic ToNumber for BigInt operands (§21.1.1.1 step 5
/// converts `Number(bigint)` to the nearest `f64` instead of
/// throwing). Symbol arguments still raise TypeError.
pub(crate) fn to_number_for_number_ctor(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    input: &Value,
) -> Result<NumberValue, CommittedValueError> {
    let primitive = interp.evaluate_to_primitive(stack, context, input, ToPrimitiveHint::Number)?;
    if let Some(b) = primitive.as_big_int() {
        return Ok(NumberValue::from_f64(b.to_f64(&interp.gc_heap)));
    }
    primitive_to_number(interp, &primitive).map_err(CommittedValueError::JavaScript)
}

#[allow(dead_code)]
/// §7.1.20 ToLength — ToIntegerOrInfinity clamped to
/// [0, 2^53 - 1], with full user coercion (valueOf / @@toPrimitive)
/// and abrupt completions propagated.
pub(crate) fn to_length_or_throw(
    interp: &mut crate::Interpreter,
    stack: &mut ActivationStack,
    context: &crate::ExecutionContext,
    value: &crate::Value,
) -> Result<usize, CommittedValueError> {
    let number = to_number_or_throw(interp, stack, context, value)?;
    let n = number.as_f64();
    if n.is_nan() || n <= 0.0 {
        return Ok(0);
    }
    Ok(n.trunc().min(9_007_199_254_740_991.0) as usize)
}

/// §7.1.13 ToBigInt. Resolve objects once, then parse strings from
/// their code units before allocating the result.
pub(crate) fn to_big_int_or_throw(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    input: &Value,
) -> Result<BigIntValue, CommittedValueError> {
    let primitive = interp.evaluate_to_primitive(stack, context, input, ToPrimitiveHint::Number)?;
    primitive_to_big_int(interp, primitive)
}

/// Shared ToBigInt tail for already converted inputs.
pub(crate) fn primitive_to_big_int(
    interp: &mut Interpreter,
    primitive: Value,
) -> Result<BigIntValue, CommittedValueError> {
    if let Some(b) = primitive.as_big_int() {
        return Ok(b);
    }
    if let Some(b) = primitive.as_boolean() {
        return BigIntValue::from_i32(&mut interp.gc_heap, if b { 1 } else { 0 })
            .map_err(crate::oom_to_vm)
            .map_err(CommittedValueError::JavaScript);
    }
    if let Some(s) = primitive.as_string(&interp.gc_heap) {
        let parsed = ParsedInteger::from_string(s, &interp.gc_heap);
        let parsed = parsed.as_ref().ok_or_else(|| {
            let text = s.to_lossy_string(&interp.gc_heap);
            CommittedValueError::JavaScript(
                interp.err_syntax((format!("Cannot convert {text:?} to a BigInt")).into()),
            )
        })?;
        return parsed
            .allocate(&mut interp.gc_heap)
            .map_err(crate::oom_to_vm)
            .map_err(CommittedValueError::JavaScript);
    }
    if primitive.is_number() {
        return Err(CommittedValueError::JavaScript(interp.err_type(
            ("Cannot convert a Number to a BigInt".to_string()).into(),
        )));
    }
    if primitive.is_symbol() {
        return Err(CommittedValueError::JavaScript(interp.err_type(
            ("Cannot convert a Symbol value to a BigInt".to_string()).into(),
        )));
    }
    Err(CommittedValueError::JavaScript(interp.err_type(
        ("Cannot convert value to a BigInt".to_string()).into(),
    )))
}

/// Native ToIndex checks the range only after observable integer conversion.
pub(crate) fn to_index_or_throw(
    ctx: &mut crate::NativeCtx<'_>,
    value: Value,
    name: &'static str,
) -> Result<usize, crate::NativeError> {
    let n = if value.is_number() {
        crate::number::parse::to_integer_or_infinity(&value, ctx.heap())
    } else {
        let context = ctx
            .context_ref()
            .ok_or(crate::NativeError::InvalidOperand)?;
        ctx.with_turn_parts(|vm, stack| {
            vm.integer_or_infinity_for_arg(stack, context, Some(&value))
                .map_err(|error| error.into_native(vm, name))
        })?
    };
    if !(0.0..=9_007_199_254_740_991.0).contains(&n) {
        return Err(crate::NativeError::RangeError {
            name,
            reason: "index out of range [0, 2^53 - 1]".to_owned(),
        });
    }
    Ok(n as usize)
}
