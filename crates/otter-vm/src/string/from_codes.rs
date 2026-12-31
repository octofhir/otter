//! Numeric and coercing construction of JavaScript strings from codes.
//!
//! # Contents
//! - [Encoding] defines the input policy shared by native calls and leaf probes.
//! - [build] streams numbers into UTF-16 and switches to rooted conversion
//!   at the first argument that may require observable work.
//!
//! # Invariants
//! - A code unit wraps modulo 65536. A code point must be exact and in range.
//! - Validation of each operand precedes conversion of the next. Surrogates
//!   are legal individual code points and must survive the conversion.
//! - Only owned code units and traced pending arguments span JS reentry.
//!
//! # See also
//! - [super::statics] installs both methods on the String constructor.
//! - [crate::runtime_stubs] exposes single-operand pre-effect probes.

#![forbid(unsafe_code)]

use super::JsString;
use crate::{Local, NativeCtx, NativeError, NumberValue, Value, ValueWindow};
use smallvec::SmallVec;

type Units = SmallVec<[u16; 8]>;

#[derive(Clone, Copy)]
pub(crate) enum Encoding {
    CodeUnit,
    CodePoint,
}

impl Encoding {
    fn name(self) -> &'static str {
        match self {
            Self::CodeUnit => "String.fromCharCode",
            Self::CodePoint => "String.fromCodePoint",
        }
    }

    fn code(self, number: NumberValue) -> Option<u32> {
        match self {
            Self::CodeUnit => Some(u32::from(match number {
                NumberValue::Smi(value) => value as u16,
                NumberValue::Double(value) => to_uint16(value),
            })),
            Self::CodePoint => {
                let value = number.as_f64();
                let code = value as u32;
                // Numeric equality accepts -0. The round trip excludes NaN,
                // fractions and saturated casts before any narrowing.
                (code <= 0x10ffff && f64::from(code) == value).then_some(code)
            }
        }
    }

    pub(crate) fn shared(self, number: NumberValue, heap: &otter_gc::GcHeap) -> Option<JsString> {
        let unit = u16::try_from(self.code(number)?).ok()?;
        JsString::shared_unit_string(1, Some(unit), heap)
    }

    fn append(self, number: NumberValue, units: &mut Units) -> Result<(), NativeError> {
        let code = self.code(number).ok_or_else(|| NativeError::RangeError {
            name: self.name(),
            reason: format!("invalid code point {}", number.as_f64()),
        })?;
        if code <= 0xffff {
            units.push(code as u16);
        } else {
            let rest = code - 0x10000;
            units.push(0xd800 | (rest >> 10) as u16);
            units.push(0xdc00 | (rest & 0x3ff) as u16);
        }
        Ok(())
    }
}

pub(crate) fn string_from_char_code(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    build(Encoding::CodeUnit, ctx, args)
}

pub(crate) fn string_from_code_point(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    build(Encoding::CodePoint, ctx, args)
}

fn build(
    encoding: Encoding,
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    if args.len() == 1
        && let Some(number) = args.at(0).as_number()
        && let Some(shared) = encoding.shared(number, ctx.heap())
    {
        return Ok(Value::string(shared));
    }
    let mut units = Units::with_capacity(args.len());
    for (index, arg) in args.iter().enumerate() {
        let Some(number) = arg.as_number() else {
            coerce_tail(encoding, ctx, args.tail(index), &mut units)?;
            break;
        };
        encoding.append(number, &mut units)?;
    }
    JsString::from_utf16_units(&units, ctx.heap_mut())
        .map(Value::string)
        .map_err(|_| NativeError::TypeError {
            name: encoding.name(),
            reason: "string allocation failed".to_string(),
        })
}

fn coerce_tail(
    encoding: Encoding,
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    units: &mut Units,
) -> Result<(), NativeError> {
    let exec = ctx
        .execution_context()
        .cloned()
        .ok_or_else(|| NativeError::TypeError {
            name: encoding.name(),
            reason: "no execution context available".to_string(),
        })?;
    ctx.scope(|mut scope| {
        let pending: SmallVec<[Local<'_>; 4]> = args.iter().map(|arg| scope.value(arg)).collect();
        for argument in pending {
            let value = scope.raw(argument);
            let number = scope
                .with_turn_parts(|interp, stack| {
                    crate::coerce::to_number_or_throw(interp, stack, &exec, &value)
                })
                .map_err(|error| {
                    error.into_native(scope.context().interp_mut(), encoding.name())
                })?;
            encoding.append(number, units)?;
        }
        Ok(())
    })
}

/// ECMA-262 §7.1.21 ToUint16.
///
/// 1. Let `number` be `? ToNumber(argument)` (assumed already
///    performed by the caller; this helper operates on the resulting
///    `f64`).
/// 2. If `number` is `NaN`, `+0`, `-0`, or non-finite, return `0`.
/// 3. Otherwise let `int` be `sign(number) * floor(abs(number))` and
///    return `int modulo 2^16`.
///
/// The `rem_euclid` step keeps the result non-negative without an
/// explicit sign branch and avoids the saturating-cast trap when
/// converting a very large `f64` directly to `u16`.
fn to_uint16(n: f64) -> u16 {
    if (0.0..65536.0).contains(&n) {
        return n as u16;
    }
    if !n.is_finite() {
        return 0;
    }
    let truncated = n.trunc();
    (truncated.rem_euclid(65536.0) as u32) as u16
}

#[cfg(test)]
mod tests {
    use super::to_uint16;

    #[test]
    fn to_uint16_collapses_non_finite_to_zero() {
        assert_eq!(to_uint16(f64::NAN), 0);
        assert_eq!(to_uint16(f64::INFINITY), 0);
        assert_eq!(to_uint16(f64::NEG_INFINITY), 0);
    }

    #[test]
    fn to_uint16_truncates_toward_zero_then_mods() {
        assert_eq!(to_uint16(0.0), 0);
        assert_eq!(to_uint16(-0.0), 0);
        assert_eq!(to_uint16(65.999), 65);
        assert_eq!(to_uint16(-1.5), u16::MAX); // (-1).rem_euclid(2^16) == 65535
        assert_eq!(to_uint16(65536.0), 0);
        assert_eq!(to_uint16(65537.0), 1);
        assert_eq!(to_uint16(0x1_0000_0001u64 as f64), 1);
    }

    #[test]
    fn to_uint16_handles_string_like_input_via_caller_coercion() {
        // Caller passes ToNumber("72") == 72.0 down here.
        assert_eq!(to_uint16(72.0), 72);
    }
}
