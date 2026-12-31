//! Numeric Math operations shared by the interpreter and native tiers.
//!
//! # Contents
//! - [evaluate] applies one non-allocating scalar operation.
//! - [arguments] dispatches already converted arguments of arbitrary arity.
//! - [probe] reads a numeric call window without creating a conversion buffer.
//!
//! # Invariants
//! - No allocation, heap access, coercion or callback occurs in scalar code.
//! - Missing inputs become NaN. Variadic methods consume the entire window.
//! - Random state belongs to the caller and cannot enter a pure leaf.
//!
//! # See also
//! - [super::coercion] owns observable conversions and moving roots.

#![forbid(unsafe_code)]

use crate::{
    Value, ValueWindow,
    number::{NumberValue, bitwise},
};
use otter_bytecode::method_id::MathMethod as M;

#[inline]
pub(super) fn probe(method: M, args: ValueWindow<'_>) -> Option<Value> {
    if args.len() != method.scalar_arity() || method == M::Random {
        return None;
    }
    let left = args.at(0).as_f64()?;
    let right = if args.len() == 2 {
        args.at(1).as_f64()?
    } else {
        f64::NAN
    };
    Some(Value::number_f64(evaluate(method, left, right)))
}

pub(super) fn arguments(method: M, mut operands: impl Iterator<Item = f64>) -> f64 {
    match method {
        M::Random => super::random_number().as_f64(),
        M::Min | M::Max => {
            let initial = if method == M::Min {
                f64::INFINITY
            } else {
                f64::NEG_INFINITY
            };
            operands.fold(initial, |x, y| evaluate(method, x, y))
        }
        M::Hypot => operands.fold(0.0_f64, f64::hypot),
        _ => evaluate(
            method,
            operands.next().unwrap_or(f64::NAN),
            operands.next().unwrap_or(f64::NAN),
        ),
    }
}

/// Arithmetic only. Leaf callers with one operand ignore the second word.
#[inline]
pub(crate) fn evaluate(method: M, x: f64, y: f64) -> f64 {
    match method {
        M::Abs => x.abs(),
        M::Acos => x.acos(),
        M::Acosh => x.acosh(),
        M::Asin => x.asin(),
        M::Asinh => x.asinh(),
        M::Atan => x.atan(),
        M::Atan2 => x.atan2(y),
        M::Atanh => atanh(x),
        M::Cbrt => x.cbrt(),
        M::Ceil => x.ceil(),
        M::Clz32 => f64::from(bitwise::to_uint32(NumberValue::Double(x)).leading_zeros()),
        M::Cos => x.cos(),
        M::Cosh => x.cosh(),
        M::Exp => x.exp(),
        M::Expm1 => x.exp_m1(),
        M::Floor => x.floor(),
        M::F16round => {
            use crate::binary::typed_array::{f16_bits_to_f64, f64_to_f16_bits};
            f16_bits_to_f64(f64_to_f16_bits(x))
        }
        M::Fround => f64::from(x as f32),
        M::Hypot => x.hypot(y),
        M::Imul => {
            let a = bitwise::to_int32(NumberValue::Double(x));
            let b = bitwise::to_int32(NumberValue::Double(y));
            f64::from(a.wrapping_mul(b))
        }
        M::Log => x.ln(),
        M::Log10 => x.log10(),
        M::Log1p => x.ln_1p(),
        M::Log2 => x.log2(),
        M::Min | M::Max if x.is_nan() || y.is_nan() => f64::NAN,
        M::Min => {
            if y < x || (x == 0.0 && y == 0.0 && y.is_sign_negative()) {
                y
            } else {
                x
            }
        }
        M::Max => {
            if y > x || (x == 0.0 && y == 0.0 && x.is_sign_negative()) {
                y
            } else {
                x
            }
        }
        M::Pow => bitwise::pow(NumberValue::Double(x), NumberValue::Double(y)).as_f64(),
        M::Random => f64::NAN,
        M::Round => round(x),
        M::Sign if x == 0.0 || x.is_nan() => x,
        M::Sign => x.signum(),
        M::Sin => x.sin(),
        M::Sinh => x.sinh(),
        M::Sqrt => x.sqrt(),
        M::Tan => x.tan(),
        M::Tanh => x.tanh(),
        M::Trunc => x.trunc(),
    }
}

fn round(f: f64) -> f64 {
    // ES spec: half-to-positive-infinity (so .5 rounds up, -.5
    // rounds toward zero). Rust's `f64::round` rounds half-away-
    // from-zero, which differs for negative half-integers.
    if f.is_nan() || f.is_infinite() || f == 0.0 {
        // Preserves NaN, ±Infinity, and the sign of ±0.
        f
    } else {
        // §21.3.2.28 half-to-positive-infinity. `(f + 0.5).floor()` is
        // imprecise: for f = 0.49999999999999994 the sum rounds up to 1
        // and yields 1 instead of the spec's +0. Round from the integer
        // floor and its fractional part instead, so the addition never
        // perturbs the result.
        let floor = f.floor();
        let r = if f - floor >= 0.5 { floor + 1.0 } else { floor };
        // For x in [-0.5, 0) the result is -0, so restore the sign of a
        // zero result whose input was negative.
        if r == 0.0 && f < 0.0 { -0.0 } else { r }
    }
}

/// §21.3.2.7 `Math.atanh` with fdlibm's argument reduction.
///
/// `f64::atanh` evaluates `0.5 * ln_1p(2x / (1 - x))` on the signed
/// argument, so a negative `x` near `-1` computes `ln_1p` of a value
/// near `-1` and loses most of its significand. Reducing to `|x|`
/// first keeps the ratio large exactly where the cancellation would
/// otherwise happen, then the sign is restored.
fn atanh(x: f64) -> f64 {
    let t = x.abs();
    if t.is_nan() || t > 1.0 {
        return f64::NAN;
    }
    if t == 1.0 {
        return f64::INFINITY.copysign(x);
    }
    // Below 2^-28 the series is `x` to the last bit, and this also
    // carries the sign of a zero through unchanged.
    if t < 2.0_f64.powi(-28) {
        return x;
    }
    let magnitude = if t < 0.5 {
        let two_t = t + t;
        0.5 * (two_t + two_t * t / (1.0 - t)).ln_1p()
    } else {
        0.5 * ((t + t) / (1.0 - t)).ln_1p()
    };
    magnitude.copysign(x)
}
