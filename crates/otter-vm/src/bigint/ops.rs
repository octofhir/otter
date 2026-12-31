//! BigInt operators over GC handles.
//!
//! Operators copy scalar inputs into registers or pin larger operands
//! across result allocation. Multi-digit kernels write into the final
//! [`super::gc_body`] word slice. An operator whose result
//! equals an operand returns that operand: published BigInts are immutable.
//!
//! # Contents
//! - Arithmetic: [`add`], [`sub`], [`mul`], [`div`], [`rem`], [`pow`],
//!   [`neg`], [`step`].
//! - Bitwise: [`bitwise_and`], [`bitwise_or`], [`bitwise_xor`],
//!   [`bitwise_not`], [`shl`], [`shr`], [`as_int_n`], [`as_uint_n`].
//! - Comparison with a Number: [`compare_to_f64`], [`equals_f64`].
//! - [`OpError`] — failure modes the dispatcher converts to `VmError`.
//! - [`Operator`] — the binary operators by number, for compiled code.
//! - [`Product`] sizes multiplication and keeps scalar factors off the root stack.
//! - [`Sum`] sizes signed addition and subtraction before reserving words.
//!
//! # Invariants
//! - Results never exceed [`MAX_BITS`]; a larger one is
//!   [`OpError::TooBig`].
//! - Signed bitwise operations convert one word at a time, including
//!   sign-extension and the carry that crosses a word boundary.
//!
//! # See also
//! - [`super::gc_body`] lends the result digits only during initialization.
//!
//! # Spec references
//! - ECMA-262 §6.1.6.2 — BigInt operations.

#![forbid(unsafe_code)]

use std::cmp::Ordering;

use otter_gc::GcHeap;

use super::BigIntValue;
use super::digits;
use super::gc_body::{Operand, alloc_digits, no_roots, read_digits};
use otter_gc::heap::PendingRoots;

/// The largest BigInt, in bits.
pub const MAX_BITS: u64 = 1 << 30;
const MAX_DIGITS: usize = (MAX_BITS / 64) as usize;

/// Failure modes for BigInt operations.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum OpError {
    /// Divide / remainder by zero. Spec: `RangeError`.
    #[error("Division by zero")]
    DivisionByZero,
    /// Negative exponent on `**`. Spec: `RangeError`.
    #[error("Exponent must be non-negative")]
    NegativeExponent,
    /// The result exceeds [`MAX_BITS`]. `RangeError`.
    #[error("Maximum BigInt size exceeded")]
    TooBig,
    /// The result body could not be allocated.
    #[error(transparent)]
    OutOfMemory(#[from] otter_gc::OutOfMemory),
}

/// Signature of every BigInt binary operator. The visitor publishes the
/// caller's other live values to a collection the result allocation
/// triggers.
pub type Binary = fn(
    &mut GcHeap,
    BigIntValue,
    BigIntValue,
    &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError>;

/// A binary operator compiled code names by number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Operator {
    /// `+`.
    Add,
    /// `-`.
    Sub,
    /// `*`.
    Mul,
    /// `/`.
    Div,
    /// `%`.
    Rem,
    /// `&`.
    BitwiseAnd,
    /// `|`.
    BitwiseOr,
    /// `^`.
    BitwiseXor,
    /// `<<`.
    Shl,
    /// `>>`.
    Shr,
}

impl Operator {
    const ALL: [Self; 10] = [
        Self::Add,
        Self::Sub,
        Self::Mul,
        Self::Div,
        Self::Rem,
        Self::BitwiseAnd,
        Self::BitwiseOr,
        Self::BitwiseXor,
        Self::Shl,
        Self::Shr,
    ];

    /// The operator a compiled call passes as `code`.
    #[must_use]
    pub fn decode(code: i32) -> Option<Self> {
        usize::try_from(code)
            .ok()
            .and_then(|index| Self::ALL.get(index).copied())
    }

    /// The operator's function.
    #[must_use]
    pub const fn function(self) -> Binary {
        match self {
            Self::Add => add,
            Self::Sub => sub,
            Self::Mul => mul,
            Self::Div => div,
            Self::Rem => rem,
            Self::BitwiseAnd => bitwise_and,
            Self::BitwiseOr => bitwise_or,
            Self::BitwiseXor => bitwise_xor,
            Self::Shl => shl,
            Self::Shr => shr,
        }
    }
}

/// Allocate `capacity` result digits and fill them from both operands;
/// `fill` returns the result's sign.
fn binary_into(
    heap: &mut GcHeap,
    a: BigIntValue,
    b: BigIntValue,
    capacity: usize,
    roots: &mut PendingRoots<'_>,
    fill: impl FnOnce(Operand<'_>, Operand<'_>, &mut [u64]) -> bool,
) -> Result<BigIntValue, OpError> {
    if capacity > MAX_DIGITS {
        return Err(OpError::TooBig);
    }
    let result = alloc_digits(
        heap,
        capacity,
        [a.handle(), b.handle()],
        roots,
        |[left, right], out| read_digits(left, |a| read_digits(right, |b| fill(a, b, out))),
    )?;
    Ok(BigIntValue::from_handle(result))
}

/// [`binary_into`] for one operand.
fn unary_into(
    heap: &mut GcHeap,
    a: BigIntValue,
    capacity: usize,
    roots: &mut PendingRoots<'_>,
    fill: impl FnOnce(Operand<'_>, &mut [u64]) -> bool,
) -> Result<BigIntValue, OpError> {
    if capacity > MAX_DIGITS {
        return Err(OpError::TooBig);
    }
    let result = alloc_digits(heap, capacity, [a.handle()], roots, |[operand], out| {
        read_digits(operand, |a| fill(a, out))
    })?;
    Ok(BigIntValue::from_handle(result))
}

/// `lhs + rhs`.
pub fn add(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    add_signed(heap, lhs, rhs, false, roots)
}

/// `lhs - rhs`.
pub fn sub(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    if lhs.ptr_eq(rhs) {
        return Ok(BigIntValue::from_magnitude_with_roots(
            heap,
            false,
            &[],
            roots,
        )?);
    }
    add_signed(heap, lhs, rhs, true, roots)
}

/// Only dimensions and scalar results cross the allocation boundary.
enum Sum {
    Left,
    Right,
    Negate(usize),
    Scalar {
        negative: bool,
        magnitude: u128,
    },
    Wide {
        negative: bool,
        len: usize,
        kernel: AddKernel,
    },
}

enum AddKernel {
    Add,
    Subtract,
    ReverseSubtract,
}

#[inline]
fn low_pair(digits: &[u64]) -> u128 {
    u128::from(digits[0]) | (u128::from(digits.get(1).copied().unwrap_or(0)) << 64)
}

fn add_signed(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    negate_rhs: bool,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    let plan = lhs.read(heap, |an, a| {
        rhs.read(heap, |bn, b| {
            if b.is_empty() {
                return Sum::Left;
            }
            if a.is_empty() {
                return if negate_rhs {
                    Sum::Negate(b.len())
                } else {
                    Sum::Right
                };
            }
            let bn = bn != negate_rhs;
            if a.len().max(b.len()) <= 2 {
                let (x, y) = (low_pair(a), low_pair(b));
                if an != bn {
                    return Sum::Scalar {
                        negative: if x >= y { an } else { bn },
                        magnitude: x.abs_diff(y),
                    };
                }
                if let Some(magnitude) = x.checked_add(y) {
                    return Sum::Scalar {
                        negative: an,
                        magnitude,
                    };
                }
                return Sum::Wide {
                    negative: an,
                    len: 3,
                    kernel: AddKernel::Add,
                };
            }
            if an == bn {
                return Sum::Wide {
                    negative: an,
                    len: digits::sum_len(a, b),
                    kernel: AddKernel::Add,
                };
            }
            let (order, len) = digits::difference(a, b);
            let swap = order.is_lt();
            let negative = if swap { bn } else { an };
            if len <= 2 {
                // The complete difference fits the low 128 bits even if a
                // borrow propagates through a much longer cancelled prefix.
                let (large, small) = if swap { (b, a) } else { (a, b) };
                return Sum::Scalar {
                    negative,
                    magnitude: low_pair(large).wrapping_sub(low_pair(small)),
                };
            }
            Sum::Wide {
                negative,
                len,
                kernel: if swap {
                    AddKernel::ReverseSubtract
                } else {
                    AddKernel::Subtract
                },
            }
        })
    });
    match plan {
        Sum::Left => Ok(lhs),
        Sum::Right => Ok(rhs),
        Sum::Negate(len) => negate_into(heap, rhs, len, roots),
        Sum::Scalar {
            negative,
            magnitude,
        } => Ok(BigIntValue::from_pair(heap, negative, magnitude, roots)?),
        Sum::Wide {
            negative,
            len,
            kernel,
        } => binary_into(heap, lhs, rhs, len, roots, |a, b, out| {
            match kernel {
                AddKernel::Add => digits::add(a.digits, b.digits, out),
                AddKernel::Subtract => digits::sub(a.digits, b.digits, out),
                AddKernel::ReverseSubtract => digits::sub(b.digits, a.digits, out),
            }
            negative
        }),
    }
}

/// `value + 1` (`up`) or `value - 1`: `++` / `--`.
pub fn step(heap: &mut GcHeap, value: BigIntValue, up: bool) -> Result<BigIntValue, OpError> {
    step_signed(heap, value, up, false)
}

/// `~x` uses the same magnitude as `x + 1`, with the opposite sign.
#[inline]
fn step_signed(
    heap: &mut GcHeap,
    value: BigIntValue,
    up: bool,
    invert: bool,
) -> Result<BigIntValue, OpError> {
    // A single borrow handles scalar operands and determines whether a
    // carry or borrow crosses the high word of a larger magnitude.
    let (capacity, scalar) = value.read(heap, |negative, words| {
        if words.len() <= 1 {
            let x = i128::from(words.first().copied().unwrap_or(0));
            let signed = if negative { -x } else { x };
            return (0, if up { signed + 1 } else { signed - 1 });
        }
        let len = if negative != up {
            digits::sum_len(words, &[1])
        } else {
            digits::difference(words, &[1]).1
        };
        (len, 0)
    });
    if capacity == 0 {
        return Ok(BigIntValue::from_i128(
            heap,
            if invert { -scalar } else { scalar },
        )?);
    }
    unary_into(heap, value, capacity, &mut no_roots, |a, out| {
        if a.negative != up {
            digits::add(a.digits, &[1], out);
        } else {
            digits::sub(a.digits, &[1], out);
        }
        a.negative != invert
    })
}

/// Compute the required tail size while both operands are borrowed.
/// Only values, dimensions and operand selection survive the borrow.
enum Product {
    Left,
    Right,
    Scalar(bool, u128),
    Scale {
        left: bool,
        factor: u64,
        negative: bool,
        len: usize,
    },
    Square(usize),
    Wide(usize),
}

/// `lhs * rhs`.
pub fn mul(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    let plan = lhs.read(heap, |an, a| {
        if a.is_empty() {
            return Product::Left;
        }
        if a.len() > 1 && lhs.ptr_eq(rhs) {
            return Product::Square(a.len());
        }
        rhs.read(heap, |bn, b| {
            if b.is_empty() || (!an && matches!(a, [1])) {
                return Product::Right;
            }
            if !bn && matches!(b, [1]) {
                return Product::Left;
            }
            let negative = an != bn;
            let (left, wide, factor) = match (a, b) {
                ([x], [y]) => return Product::Scalar(negative, u128::from(*x) * u128::from(*y)),
                ([x], _) => (false, b, *x),
                (_, [y]) => (true, a, *y),
                _ => return Product::Wide(a.len() + b.len()),
            };
            Product::Scale {
                left,
                factor,
                negative,
                len: digits::mul_digit_len(wide, factor),
            }
        })
    });
    match plan {
        Product::Left => Ok(lhs),
        Product::Right => Ok(rhs),
        Product::Scalar(negative, magnitude) => {
            Ok(BigIntValue::from_pair(heap, negative, magnitude, roots)?)
        }
        Product::Scale {
            left,
            factor,
            negative,
            len,
        } => {
            let wide = if left { lhs } else { rhs };
            if factor == 1 {
                return negate_into(heap, wide, len, roots);
            }
            unary_into(heap, wide, len, roots, |operand, out| {
                digits::mul_digit(operand.digits, factor, out);
                negative
            })
        }
        Product::Square(len) => square(heap, lhs, len, roots),
        Product::Wide(len) => binary_into(heap, lhs, rhs, len, roots, |a, b, out| {
            digits::mul_zeroed(a.digits, b.digits, out);
            a.negative != b.negative
        }),
    }
}

/// Shared by `x * x` and `x ** 2`. A single operand is reloaded after GC.
fn square(
    heap: &mut GcHeap,
    value: BigIntValue,
    len: usize,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    unary_into(heap, value, 2 * len, roots, |operand, out| {
        digits::square_zeroed(operand.digits, out);
        false
    })
}

/// Division plans own only scalar data. A power-of-two divisor reduces to
/// a shift or low-bit mask, so only the dividend may need reloading.
enum Division {
    Dividend,
    Scalar {
        negative: bool,
        magnitude: u128,
    },
    Shift {
        negative: bool,
        count: usize,
        len: usize,
    },
    Masked(Clip),
    Digit {
        divisor: u64,
        negative: bool,
        len: usize,
    },
    Difference(usize),
    Wide(usize),
}

fn divide<const REM: bool>(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    let plan = lhs.read(heap, |an, x| {
        rhs.read(heap, |bn, y| {
            if y.is_empty() {
                return Err(OpError::DivisionByZero);
            }
            if x.is_empty() {
                return Ok(Division::Dividend);
            }
            let negative = if REM { an } else { an != bn };
            if let [d] = *y {
                if !REM && d == 1 && !bn {
                    return Ok(Division::Dividend);
                }
                if let [a] = *x {
                    if REM && a < d {
                        return Ok(Division::Dividend);
                    }
                    let digit = if REM { a % d } else { a / d };
                    return Ok(Division::Scalar {
                        negative,
                        magnitude: u128::from(digit),
                    });
                }
                if REM {
                    // A remainder fits a word even for a large dividend.
                    return Ok(Division::Scalar {
                        negative,
                        magnitude: u128::from(digits::div_digit(x, d, None)),
                    });
                }
                if let [low, high] = *x {
                    let pair = (u128::from(high) << 64) | u128::from(low);
                    return Ok(Division::Scalar {
                        negative,
                        magnitude: pair / u128::from(d),
                    });
                }
                return Ok(Division::Digit {
                    divisor: d,
                    negative,
                    len: x.len() - usize::from(x[x.len() - 1] < d),
                });
            }
            Ok(match digits::compare(x, y) {
                Ordering::Less if REM => Division::Dividend,
                Ordering::Less => Division::Scalar {
                    negative: false,
                    magnitude: 0,
                },
                Ordering::Equal => Division::Scalar {
                    negative,
                    magnitude: u128::from(!REM),
                },
                Ordering::Greater if x.len() == 2 => {
                    // Both magnitudes have exactly two limbs here.
                    let a = (u128::from(x[1]) << 64) | u128::from(x[0]);
                    let b = (u128::from(y[1]) << 64) | u128::from(y[0]);
                    Division::Scalar {
                        negative,
                        magnitude: if REM { a % b } else { a / b },
                    }
                }
                Ordering::Greater if x.len() == y.len() && x[x.len() - 1] >> 1 < y[y.len() - 1] => {
                    // The top limbs alone prove x < 2*y. Skip normalized
                    // division and its scratch space for a quotient of one.
                    if !REM {
                        Division::Scalar {
                            negative,
                            magnitude: 1,
                        }
                    } else {
                        let len = digits::difference(x, y).1;
                        if len <= 2 {
                            Division::Scalar {
                                negative,
                                magnitude: low_pair(x).wrapping_sub(low_pair(y)),
                            }
                        } else {
                            Division::Difference(len)
                        }
                    }
                }
                Ordering::Greater if single_bit(y) => {
                    if REM {
                        // Full words below the divisor's one bit, then the
                        // portion below that bit in its most significant word.
                        let mask = y[y.len() - 1] - 1;
                        Division::Masked(clip_magnitude(x, y.len(), mask, negative, false))
                    } else {
                        let count = (bit_length(y) - 1) as usize;
                        Division::Shift {
                            negative,
                            count,
                            len: (bit_length(x) as usize - count).div_ceil(64),
                        }
                    }
                }
                Ordering::Greater if REM => Division::Wide(y.len()),
                Ordering::Greater => {
                    let offset = x.len() - y.len();
                    let high = offset == 0 || !digits::compare(&x[offset..], y).is_lt();
                    Division::Wide(offset + usize::from(high))
                }
            })
        })
    })?;
    match plan {
        Division::Dividend => Ok(lhs),
        Division::Scalar {
            negative,
            magnitude,
        } => Ok(BigIntValue::from_pair(heap, negative, magnitude, roots)?),
        Division::Masked(plan) => apply_clip(heap, lhs, plan, roots),
        Division::Digit {
            divisor,
            negative,
            len,
        } => unary_into(heap, lhs, len, roots, |a, out| {
            digits::div_digit(a.digits, divisor, Some(out));
            negative
        }),
        Division::Shift {
            negative,
            count,
            len,
        } => unary_into(heap, lhs, len, roots, |a, out| {
            // Division truncates toward zero, unlike arithmetic right shift.
            digits::shr_truncated(a.digits, count, out);
            negative
        }),
        Division::Difference(len) => binary_into(heap, lhs, rhs, len, roots, |a, b, out| {
            digits::sub(a.digits, b.digits, out);
            a.negative
        }),
        Division::Wide(capacity) => binary_into(heap, lhs, rhs, capacity, roots, |a, b, out| {
            if REM {
                digits::div_knuth(a.digits, b.digits, None, Some(out));
                a.negative
            } else {
                digits::div_knuth(a.digits, b.digits, Some(out), None);
                a.negative != b.negative
            }
        }),
    }
}

/// `lhs / rhs`, truncated toward zero.
pub fn div(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    divide::<false>(heap, lhs, rhs, roots)
}

/// `lhs % rhs` with the sign of the dividend.
pub fn rem(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    divide::<true>(heap, lhs, rhs, roots)
}

/// `base ** exponent`.
pub fn pow(
    heap: &mut GcHeap,
    base: BigIntValue,
    exponent: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    // Only the low bit matters for (-1) ** n. Saturating every wide
    // exponent to the same odd value would lose the parity of even n.
    let (negative, exponent, odd) = exponent.read(heap, |negative, d| {
        let low = d.first().copied().unwrap_or(0);
        (
            negative,
            if d.len() > 1 { u64::MAX } else { low },
            low & 1 != 0,
        )
    });
    if negative {
        return Err(OpError::NegativeExponent);
    }
    if exponent == 0 {
        return Ok(BigIntValue::from_pair(heap, false, 1, roots)?);
    }
    if exponent == 1 {
        return Ok(base);
    }
    let (base_negative, base_bits, single_bit, scalar) = base.read(heap, |negative, d| {
        (
            negative,
            bit_length(d),
            single_bit(d),
            match d {
                [only] => Some(*only),
                _ => None,
            },
        )
    });
    if base_bits <= 1 {
        if base_negative && !odd {
            return Ok(BigIntValue::from_pair(heap, false, 1, roots)?);
        }
        return Ok(base);
    }
    // The highest result bit is at least this high, exactly so for 2^k.
    let bit = (base_bits - 1).saturating_mul(exponent);
    if bit >= MAX_BITS {
        return Err(OpError::TooBig);
    }
    if single_bit {
        let index = bit as usize / 64;
        let handle = alloc_digits(heap, index + 1, [], roots, |[], out| {
            out[index] = 1u64 << (bit % 64);
            base_negative && odd
        })?;
        return Ok(BigIntValue::from_handle(handle));
    }
    if bit < 128
        && let Some(word) = scalar
        && let Some(magnitude) = u128::from(word).checked_pow(exponent as u32)
    {
        return Ok(BigIntValue::from_pair(
            heap,
            base_negative && odd,
            magnitude,
            roots,
        )?);
    }
    if exponent == 2 {
        return square(heap, base, base_bits.div_ceil(64) as usize, roots);
    }
    // The lower bound above already excludes huge exponents. The upper
    // bound below covers every intermediate because |base| is at least 2.
    if base_bits * exponent <= 64 * POWER_WORDS as u64 {
        return bounded_power(heap, base, exponent as u32, base_negative && odd, roots);
    }
    let result = base.to_num(heap).pow(exponent as u32);
    if result.bits() > MAX_BITS {
        return Err(OpError::TooBig);
    }
    Ok(BigIntValue::from_num_with_roots(heap, &result, roots)?)
}

// Keep both buffers below the threshold where multiplication allocates.
const POWER_WORDS: usize = 16;
const _: () = assert!(POWER_WORDS < digits::KARATSUBA_THRESHOLD);

/// Keep stack temporaries off the scalar and power-of-two paths.
#[inline(never)]
fn bounded_power(
    heap: &mut GcHeap,
    base: BigIntValue,
    exponent: u32,
    negative: bool,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    let mut stack = [[0; POWER_WORDS + 1]; 2];
    let buffers = stack.each_mut().map(|words| words.as_mut_slice());
    let magnitude = base.read(heap, move |_, words| {
        digits::pow_bounded(words, exponent, buffers)
    });
    Ok(BigIntValue::from_magnitude_with_roots(
        heap, negative, magnitude, roots,
    )?)
}

/// Unary `-`.
pub fn neg(heap: &mut GcHeap, value: BigIntValue) -> Result<BigIntValue, OpError> {
    let len = value.sign_len(heap).1;
    if len == 0 {
        return Ok(value);
    }
    negate_into(heap, value, len, &mut no_roots)
}

fn negate_into(
    heap: &mut GcHeap,
    value: BigIntValue,
    len: usize,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    unary_into(heap, value, len, roots, |a, out| {
        out.copy_from_slice(a.digits);
        !a.negative
    })
}

/// `~value`, which is `-value - 1`.
pub fn bitwise_not(heap: &mut GcHeap, value: BigIntValue) -> Result<BigIntValue, OpError> {
    step_signed(heap, value, true, true)
}

/// Negation modulo a growing power of two, least significant word first.
/// The unsigned case passes words through. A negative input propagates
/// its carry only while the magnitude has trailing zero words.
#[inline]
fn complement(negative: bool) -> impl FnMut(u64) -> u64 {
    let mask = 0u64.wrapping_sub(u64::from(negative));
    let mut carry = negative;
    move |word| {
        let (converted, next) = (word ^ mask).overflowing_add(u64::from(carry));
        carry = next;
        converted
    }
}

/// Sign extension determines the result sign before visiting any word.
/// Convert each input into two's complement, apply the operation and
/// convert back into the final magnitude in a single forward pass.
#[inline]
fn signed_bitwise(
    a: Operand<'_>,
    b: Operand<'_>,
    out: &mut [u64],
    op: impl Fn(u64, u64) -> u64,
) -> bool {
    let negative = op(u64::from(a.negative), u64::from(b.negative)) != 0;
    let mut left = complement(a.negative);
    let mut right = complement(b.negative);
    let mut result = complement(negative);
    for (index, dst) in out.iter_mut().enumerate() {
        let x = left(a.digits.get(index).copied().unwrap_or(0));
        let y = right(b.digits.get(index).copied().unwrap_or(0));
        *dst = result(op(x, y));
    }
    negative
}

/// `out += 1` in place; the capacity holds the carry.
fn increment(out: &mut [u64]) {
    for digit in out {
        let (sum, carry) = digit.overflowing_add(1);
        *digit = sum;
        if !carry {
            return;
        }
    }
}

/// The operation sees one explicit word and the sign extension above it.
/// A negative result with zero low word is -2^64, which needs two limbs.
#[inline]
fn bitwise_scalar(
    heap: &mut GcHeap,
    negative: bool,
    low: u64,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    let magnitude = if negative {
        (1_u128 << 64) - u128::from(low)
    } else {
        u128::from(low)
    };
    Ok(BigIntValue::from_pair(heap, negative, magnitude, roots)?)
}

/// A nonzero single-limb operand as its sign extension and low word.
#[inline]
fn signed_word(heap: &GcHeap, value: BigIntValue) -> (bool, u64) {
    value.read(heap, |negative, words| {
        debug_assert_eq!(words.len(), 1);
        (
            negative,
            if negative {
                words[0].wrapping_neg()
            } else {
                words[0]
            },
        )
    })
}

/// An extended one-word mask either fixes the entire high part (AND with
/// a positive mask, OR with a negative one), preserves it or inverts it.
/// In sign-magnitude form preservation and inversion both reuse the high
/// magnitude, apart from a possible carry across the low-word boundary.
fn bitwise_mask(
    heap: &mut GcHeap,
    wide: BigIntValue,
    mask: BigIntValue,
    roots: &mut PendingRoots<'_>,
    word: impl Fn(u64, u64) -> u64,
) -> Result<BigIntValue, OpError> {
    let (mask_negative, mask_low) = signed_word(heap, mask);
    let sign = u64::from(mask_negative);
    let fixed = word(0, sign) == word(1, sign);
    let plan = wide.read(heap, |negative, digits| {
        let input = if negative {
            digits[0].wrapping_neg()
        } else {
            digits[0]
        };
        let low = word(input, mask_low);
        let output_negative = word(u64::from(negative), sign) != 0;
        if fixed {
            return Some((output_negative, low, 0, Ordering::Equal));
        }
        if input == low && negative == output_negative {
            return None;
        }
        // Negating a magnitude carries beyond the first word exactly
        // when that word is zero. Subtract the input carry, add the output
        // carry. If they cancel the rest is a contiguous copy.
        let change = (output_negative && low == 0).cmp(&(negative && input == 0));
        let high = &digits[1..];
        let len = match change {
            Ordering::Equal => high.len(),
            Ordering::Greater => digits::sum_len(high, &[1]),
            Ordering::Less => digits::difference(high, &[1]).1,
        };
        Some((output_negative, low, len, change))
    });
    let Some((negative, low, high_len, change)) = plan else {
        return Ok(wide);
    };
    if high_len == 0 {
        if negative == mask_negative && low == mask_low {
            return Ok(mask);
        }
        return bitwise_scalar(heap, negative, low, roots);
    }
    unary_into(heap, wide, high_len + 1, roots, |a, out| {
        out[0] = if negative { low.wrapping_neg() } else { low };
        let high = &a.digits[1..];
        match change {
            Ordering::Equal => out[1..].copy_from_slice(high),
            Ordering::Greater => digits::add(high, &[1], &mut out[1..]),
            Ordering::Less => digits::sub(high, &[1], &mut out[1..]),
        }
        negative
    })
}

/// Select from the fixed headers. Only operations with two wide inputs
/// need the two-operand allocation path. All three operators commute.
#[inline(always)]
fn bitwise(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
    word: impl Fn(u64, u64) -> u64,
    positive: impl Fn(&[u64], &[u64], &mut [u64]),
    capacity: impl FnOnce((bool, usize), (bool, usize)) -> usize,
) -> Result<BigIntValue, OpError> {
    let a = lhs.sign_len(heap);
    let b = rhs.sign_len(heap);
    if a.1 <= 1 || b.1 <= 1 {
        // With one zero input AND selects zero, OR and XOR the other input.
        if a.1 == 0 {
            return Ok(if word(0, 1) == 0 { lhs } else { rhs });
        }
        if b.1 == 0 {
            return Ok(if word(1, 0) == 0 { rhs } else { lhs });
        }
        if a.1 > 1 {
            return bitwise_mask(heap, lhs, rhs, roots, word);
        }
        if b.1 > 1 {
            return bitwise_mask(heap, rhs, lhs, roots, word);
        }
        let x = signed_word(heap, lhs);
        let y = signed_word(heap, rhs);
        let low = word(x.1, y.1);
        let negative = word(u64::from(x.0), u64::from(y.0)) != 0;
        // AND and OR often preserve an operand when applying a mask.
        if word(1, 1) != 0 {
            if (negative, low) == x {
                return Ok(lhs);
            }
            if (negative, low) == y {
                return Ok(rhs);
            }
        }
        return bitwise_scalar(heap, negative, low, roots);
    }
    binary_into(heap, lhs, rhs, capacity(a, b), roots, |a, b, out| {
        if a.negative || b.negative {
            signed_bitwise(a, b, out, word)
        } else {
            positive(a.digits, b.digits, out);
            false
        }
    })
}

/// `lhs & rhs` in two's complement.
pub fn bitwise_and(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    if lhs.ptr_eq(rhs) {
        return Ok(lhs);
    }
    bitwise(
        heap,
        lhs,
        rhs,
        roots,
        |x, y| x & y,
        digits::and,
        |(an, a), (bn, b)| match (an, bn) {
            (false, false) => a.min(b),
            (true, true) => a.max(b) + 1,
            (false, true) => a,
            (true, false) => b,
        },
    )
}

/// `lhs | rhs` in two's complement.
pub fn bitwise_or(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    if lhs.ptr_eq(rhs) {
        return Ok(lhs);
    }
    bitwise(
        heap,
        lhs,
        rhs,
        roots,
        |x, y| x | y,
        digits::or,
        |(an, a), (bn, b)| match (an, bn) {
            (false, false) => a.max(b),
            // Setting bits can only move a negative operand toward zero.
            (true, true) => a.min(b),
            (false, true) => b,
            (true, false) => a,
        },
    )
}

/// `lhs ^ rhs` in two's complement.
pub fn bitwise_xor(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    if lhs.ptr_eq(rhs) {
        return Ok(BigIntValue::from_magnitude_with_roots(
            heap,
            false,
            &[],
            roots,
        )?);
    }
    bitwise(
        heap,
        lhs,
        rhs,
        roots,
        |x, y| x ^ y,
        digits::xor,
        |(an, a), (bn, b)| a.max(b) + usize::from(an != bn),
    )
}

/// A shift count: its direction and size, `None` past every possible
/// result width.
fn shift_count(heap: &GcHeap, count: BigIntValue) -> (bool, Option<usize>) {
    count.read(heap, |negative, d| match *d {
        [] => (negative, Some(0)),
        [n] if n <= MAX_BITS => (negative, Some(n as usize)),
        _ => (negative, None),
    })
}

/// `lhs << rhs`; a negative count shifts right.
pub fn shl(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    let (right, count) = shift_count(heap, rhs);
    shift(heap, lhs, right, count, roots)
}

/// `lhs >> rhs`, rounding toward negative infinity; a negative count shifts
/// left. There is no BigInt `>>>`: the dispatcher rejects it.
pub fn shr(
    heap: &mut GcHeap,
    lhs: BigIntValue,
    rhs: BigIntValue,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    let (left, count) = shift_count(heap, rhs);
    shift(heap, lhs, !left, count, roots)
}

/// A shifted scalar can be published directly. Only larger results need a
/// post-admission read of the source.
enum Shift {
    Identity,
    Scalar { negative: bool, magnitude: u128 },
    Wide { len: usize, round: bool },
}

fn shift(
    heap: &mut GcHeap,
    value: BigIntValue,
    right: bool,
    count: Option<usize>,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    let count = count.unwrap_or(usize::MAX);
    if count == 0 {
        return Ok(value);
    }
    let plan = value.read(heap, |negative, digits| {
        let width = bit_length(digits) as usize;
        if width == 0 || (right && negative && width == 1) {
            return Ok(Shift::Identity);
        }
        if right && count >= width {
            return Ok(Shift::Scalar {
                negative,
                magnitude: u128::from(negative),
            });
        }
        let bits = if right {
            width - count
        } else {
            let bits = width.saturating_add(count);
            if bits > MAX_BITS as usize {
                return Err(OpError::TooBig);
            }
            bits
        };
        let round = right && negative && digits::shift_loses_bits(digits, count);
        if bits <= 128 {
            let magnitude = if digits.len() <= 2 {
                let pair = low_pair(digits);
                if right { pair >> count } else { pair << count }
            } else {
                // A larger source can fit only after a right shift.
                let mut pair = [0u64; 2];
                digits::shr_truncated(digits, count, &mut pair);
                (u128::from(pair[1]) << 64) | u128::from(pair[0])
            };
            if let Some(magnitude) = magnitude.checked_add(u128::from(round)) {
                return Ok(Shift::Scalar {
                    negative,
                    magnitude,
                });
            }
        }
        // Only all-ones retained words can carry into another limb.
        let extra = round && bits.is_multiple_of(64) && retained_ones(digits, count);
        Ok(Shift::Wide {
            len: bits.div_ceil(64) + usize::from(extra),
            round,
        })
    })?;
    match plan {
        Shift::Identity => Ok(value),
        Shift::Scalar {
            negative,
            magnitude,
        } => Ok(BigIntValue::from_pair(heap, negative, magnitude, roots)?),
        Shift::Wide { len, round } => unary_into(heap, value, len, roots, |a, out| {
            if right {
                digits::shr_truncated(a.digits, count, out);
                if round {
                    increment(out);
                }
            } else {
                digits::shl_zeroed(a.digits, count, out);
            }
            a.negative
        }),
    }
}

/// The retained bit count is a positive multiple of 64. For a partial
/// shift, the high and low source fragments form one word together.
fn retained_ones(digits: &[u64], count: usize) -> bool {
    let words = &digits[count / 64..];
    let bits = count % 64;
    if bits == 0 {
        return words.iter().rev().all(|&word| word == u64::MAX);
    }
    let (&top, rest) = words.split_last().expect("retained words");
    top == (1u64 << bits) - 1
        && rest[0] >> bits == u64::MAX >> bits
        && rest[1..].iter().all(|&word| word == u64::MAX)
}

fn bit_length(magnitude: &[u64]) -> u64 {
    magnitude.last().map_or(0, |top| {
        (magnitude.len() as u64 - 1) * 64 + u64::from(64 - top.leading_zeros())
    })
}

fn single_bit(digits: &[u64]) -> bool {
    digits
        .split_last()
        .is_some_and(|(&top, low)| top.is_power_of_two() && low.iter().all(|&word| word == 0))
}

/// §21.2.2.2 BigInt.asUintN: `value` modulo `2^bits`.
pub fn as_uint_n(heap: &mut GcHeap, bits: u64, value: BigIntValue) -> Result<BigIntValue, OpError> {
    clip::<false>(heap, bits, value)
}

/// §21.2.2.1 BigInt.asIntN: `value` modulo `2^bits` as a signed integer.
pub fn as_int_n(heap: &mut GcHeap, bits: u64, value: BigIntValue) -> Result<BigIntValue, OpError> {
    clip::<true>(heap, bits, value)
}

/// No borrowed words survive admission. Only wide results reload their input.
enum Clip {
    Identity,
    Scalar {
        negative: bool,
        magnitude: u128,
    },
    Words {
        negative: bool,
        invert: bool,
        len: usize,
        mask: u64,
    },
}

fn clip_plan<const SIGNED: bool>(
    bits: u64,
    negative: bool,
    digits: &[u64],
) -> Result<Clip, OpError> {
    let width = bit_length(digits);
    let fits = if SIGNED {
        width < bits || (negative && width == bits && single_bit(digits))
    } else {
        !negative && width <= bits
    };
    if fits || digits.is_empty() {
        return Ok(Clip::Identity);
    }
    if bits == 0 {
        return Ok(Clip::Scalar {
            negative: false,
            magnitude: 0,
        });
    }
    if bits > MAX_BITS {
        return Err(OpError::TooBig);
    }
    let count = bits.div_ceil(64) as usize;
    let sign = 1u64 << ((bits - 1) % 64);
    let mask = sign | (sign - 1);
    let top = digits.get(count - 1).copied().unwrap_or(0) & mask;

    // Signed truncation keeps magnitudes below half the modulus. The
    // exact half is always negative, including for a negative input.
    let invert = if SIGNED {
        top & sign != 0 && (!negative || top != sign || digits[..count - 1].iter().any(|&w| w != 0))
    } else {
        negative
    };
    let negative = SIGNED && (negative != invert);
    Ok(clip_magnitude(digits, count, mask, negative, invert))
}

/// Keep the low words of a magnitude, optionally negating modulo the
/// retained width. A zero mask drops the entire top word.
#[inline]
fn clip_magnitude(digits: &[u64], count: usize, mask: u64, negative: bool, invert: bool) -> Clip {
    let top = digits.get(count - 1).copied().unwrap_or(0) & mask;
    // Drop high zero words before copying. For 2^bits - x, high ones
    // disappear instead. Keep the carry word if the low part is zero.
    let len = if top == 0 && count <= digits.len() {
        let low = digits::significant_len(&digits[..count - 1]);
        if invert && low != 0 { count } else { low }
    } else if invert && top == mask {
        let low = &digits[..count - 1];
        let used = low
            .iter()
            .rposition(|&w| w != u64::MAX)
            .map_or(0, |i| i + 1);
        used + usize::from(low[..used].iter().all(|&w| w == 0))
    } else {
        count
    };
    let mask = if len == count { mask } else { u64::MAX };
    if len <= 2 {
        let mut magnitude = match len {
            0 => 0,
            1 => u128::from(digits[0]),
            _ => low_pair(digits),
        };
        if invert {
            magnitude = magnitude.wrapping_neg();
        }
        let limit = if len == 2 {
            (u128::from(mask) << 64) | u128::from(u64::MAX)
        } else {
            u128::from(mask)
        };
        return Clip::Scalar {
            negative,
            magnitude: magnitude & limit,
        };
    }
    Clip::Words {
        negative,
        invert,
        len,
        mask,
    }
}

fn clip<const SIGNED: bool>(
    heap: &mut GcHeap,
    bits: u64,
    value: BigIntValue,
) -> Result<BigIntValue, OpError> {
    let plan = value.read(heap, |negative, digits| {
        clip_plan::<SIGNED>(bits, negative, digits)
    })?;
    apply_clip(heap, value, plan, &mut no_roots)
}

fn apply_clip(
    heap: &mut GcHeap,
    value: BigIntValue,
    plan: Clip,
    roots: &mut PendingRoots<'_>,
) -> Result<BigIntValue, OpError> {
    match plan {
        Clip::Identity => Ok(value),
        Clip::Scalar {
            negative,
            magnitude,
        } => Ok(BigIntValue::from_pair(heap, negative, magnitude, roots)?),
        Clip::Words {
            negative,
            invert,
            len,
            mask,
        } => unary_into(heap, value, len, roots, |a, out| {
            if invert {
                let mut convert = complement(true);
                for (i, slot) in out.iter_mut().enumerate() {
                    *slot = convert(a.digits.get(i).copied().unwrap_or(0));
                }
            } else {
                out.copy_from_slice(&a.digits[..len]);
            }
            out[len - 1] &= mask;
            negative
        }),
    }
}

/// Compare a BigInt with a Number (§6.1.6.2.12 / §7.2.13): `None` for NaN.
#[must_use]
pub fn compare_to_f64(heap: &GcHeap, lhs: BigIntValue, rhs: f64) -> Option<Ordering> {
    if rhs.is_nan() {
        return None;
    }
    if rhs.is_infinite() {
        return Some(if rhs > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    let truncated = rhs.trunc();
    let magnitude = digits::IntegralMagnitude::new(truncated);
    let rhs_negative = truncated < 0.0;
    let order = lhs.read(heap, |negative, x| match (negative, rhs_negative) {
        (false, true) => Ordering::Greater,
        (true, false) => Ordering::Less,
        (false, false) => magnitude.compare_lhs(x),
        (true, true) => magnitude.compare_lhs(x).reverse(),
    });
    Some(match order {
        // Equal integer parts: the Number's fraction decides.
        Ordering::Equal => truncated.partial_cmp(&rhs).unwrap_or(Ordering::Equal),
        other => other,
    })
}

/// Equality with a Number (§7.2.13): only an integral Number of the same
/// value is equal.
#[must_use]
pub fn equals_f64(heap: &GcHeap, lhs: BigIntValue, rhs: f64) -> bool {
    compare_to_f64(heap, lhs, rhs) == Some(Ordering::Equal)
}

/// §21.2.1.1.1 NumberToBigInt for an integral, finite double.
///
/// # Errors
/// Surfaces [`otter_gc::OutOfMemory`].
pub fn from_f64_integral(
    heap: &mut GcHeap,
    value: f64,
) -> Result<BigIntValue, otter_gc::OutOfMemory> {
    let magnitude = digits::IntegralMagnitude::new(value);
    alloc_digits(heap, magnitude.len(), [], &mut no_roots, |[], out| {
        magnitude.write_zeroed(out);
        value < 0.0
    })
    .map(BigIntValue::from_handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bigint::{BigIntBody, reload};
    use crate::heap_read::RootCurrent as _;
    use num_bigint::BigInt;
    use otter_gc::{HandleScope, Local};

    fn heap() -> GcHeap {
        GcHeap::new().expect("heap")
    }

    fn big<'s>(heap: &mut GcHeap, scope: &'s HandleScope, text: &str) -> Local<'s, BigIntBody> {
        let value = BigIntValue::from_decimal(heap, text).unwrap().unwrap();
        scope.local(value.handle(), heap)
    }

    fn apply(
        heap: &mut GcHeap,
        op: Binary,
        a: &Local<'_, BigIntBody>,
        b: &Local<'_, BigIntBody>,
    ) -> Result<BigInt, OpError> {
        let (a, b) = (reload(heap, a), reload(heap, b));
        op(heap, a, b, &mut no_roots).map(|v| v.to_num(heap))
    }

    const SAMPLES: [&str; 14] = [
        "0",
        "1",
        "-1",
        "18446744073709551615",
        "-18446744073709551615",
        "-2",
        "-18446744073709551616",
        "-340282366920938463463374607431768211455",
        "-340282366920938463463374607431768211456",
        "-340282366920938463463374607431768211457",
        "123456789012345678901234567890123456789",
        "-98765432109876543210987654321",
        "340282366920938463463374607431768211455",
        "-7",
    ];

    #[test]
    fn result_initializers_read_moved_operands_at_every_stride() {
        for stride in 1..=16 {
            let mut heap = heap();
            let scope = HandleScope::new(heap.handle_stack());
            // Three limbs force both operands through the post-admission
            // path even when smaller sums finish before allocating.
            let mut sum = BigIntValue::from_magnitude(&mut heap, false, &[0, 0, 1]).unwrap();
            let initial = scope.local(sum.handle(), &heap);
            let before = heap.collection_counters().1;
            heap.set_gc_stress(stride, false);
            for _ in 0..16 {
                let operand = reload(&heap, &initial);
                sum = add(&mut heap, sum, operand, &mut no_roots).unwrap();
                sum = step(&mut heap, sum, true).unwrap();
            }
            assert!(heap.collection_counters().1 > before, "stride {stride}");
            assert_eq!(
                sum.to_num(&heap),
                (BigInt::from(17) << 128usize) + 16u8,
                "stride {stride}"
            );
        }
    }

    #[test]
    fn binary_operators_match_reference() {
        let mut heap = heap();
        let cases: [(Binary, fn(&BigInt, &BigInt) -> Option<BigInt>); 8] = [
            (add, |a, b| Some(a + b)),
            (sub, |a, b| Some(a - b)),
            (mul, |a, b| Some(a * b)),
            (div, |a, b| (b != &BigInt::from(0)).then(|| a / b)),
            (rem, |a, b| (b != &BigInt::from(0)).then(|| a % b)),
            (bitwise_and, |a, b| Some(a & b)),
            (bitwise_or, |a, b| Some(a | b)),
            (bitwise_xor, |a, b| Some(a ^ b)),
        ];
        let scope = HandleScope::new(heap.handle_stack());
        let samples = SAMPLES.map(|x| (x.parse::<BigInt>().unwrap(), big(&mut heap, &scope, x)));
        for (op, reference) in cases {
            for (x, a) in &samples {
                for (y, b) in &samples {
                    assert_eq!(
                        apply(&mut heap, op, a, b).ok(),
                        reference(x, y),
                        "{x} op {y}"
                    );
                }
            }
        }
    }

    #[test]
    fn unary_and_shift_operators_match_reference() {
        let mut heap = heap();
        for x in SAMPLES {
            let scope = HandleScope::new(heap.handle_stack());
            let a = big(&mut heap, &scope, x);
            let r: BigInt = x.parse().unwrap();
            let unary =
                |heap: &mut GcHeap,
                 op: fn(&mut GcHeap, BigIntValue) -> Result<BigIntValue, OpError>| {
                    let value = reload(heap, &a);
                    op(heap, value).unwrap().to_num(heap)
                };
            assert_eq!(unary(&mut heap, neg), -&r);
            assert_eq!(unary(&mut heap, bitwise_not), !&r);
            assert_eq!(unary(&mut heap, |h, a| step(h, a, true)), &r + 1);
            assert_eq!(unary(&mut heap, |h, a| step(h, a, false)), &r - 1);
            for count in [0i64, 1, 63, 64, 65, 130, -1, -64, -200] {
                let c = BigIntValue::from_i64(&mut heap, count).unwrap();
                let c = scope.local(c.handle(), &heap);
                let left = apply(&mut heap, shl, &a, &c).unwrap();
                let right = apply(&mut heap, shr, &a, &c).unwrap();
                let (l, rr) = if count >= 0 {
                    (&r << count as u32, &r >> count as u32)
                } else {
                    (&r >> (-count) as u32, &r << (-count) as u32)
                };
                assert_eq!((left, right), (l, rr), "{x} shift {count}");
            }
            for bits in [0u64, 1, 7, 64, 65, 128, 200] {
                check_clip(&mut heap, &a, &r, bits);
            }
        }
    }

    fn check_exact_result(heap: &GcHeap, result: BigIntValue, expected: &BigInt) {
        assert_eq!(&result.to_num(heap), expected);
        crate::heap_read::inspect(heap, result.handle(), |pin| {
            pin.read_words(|_, words| {
                assert_eq!(words.len(), expected.bits().div_ceil(64) as usize)
            });
        });
    }

    fn check_division(
        heap: &mut GcHeap,
        dividend: &BigInt,
        divisor: &BigInt,
        exact_remainder: bool,
    ) {
        let scope = HandleScope::new(heap.handle_stack());
        let x = BigIntValue::from_num(heap, dividend).unwrap();
        let x = scope.local(x.handle(), heap);
        let y = BigIntValue::from_num(heap, divisor).unwrap();
        let y = scope.local(y.handle(), heap);
        let (a, b) = (reload(heap, &x), reload(heap, &y));
        let quotient = div(heap, a, b, &mut no_roots).unwrap();
        check_exact_result(heap, quotient, &(dividend / divisor));
        let (a, b) = (reload(heap, &x), reload(heap, &y));
        let remainder = rem(heap, a, b, &mut no_roots).unwrap();
        let expected = dividend % divisor;
        if exact_remainder {
            check_exact_result(heap, remainder, &expected);
        } else {
            assert_eq!(remainder.to_num(heap), expected);
        }
    }

    #[test]
    fn wide_division_skips_zero_high_words_and_unit_quotient_scratch() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        for bits in [261usize, 319, 2047] {
            let divisor = (BigInt::from(1) << bits) + 77u8;
            let multiple = &divisor << 192usize;
            for dividend in [
                &divisor + 5u8,
                &divisor + (BigInt::from(1) << 145usize),
                &multiple - 1u8,
                multiple,
            ] {
                let exact = dividend.bits() == divisor.bits();
                check_division(&mut heap, &-dividend, &divisor, exact);
            }
        }
    }

    #[test]
    fn single_word_division_allocates_exact_quotient_after_gc() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        for divisor in [3, 10, u64::from(u32::MAX), (1 << 32) + 1, 1 << 63, u64::MAX] {
            for top in [divisor - 1, divisor] {
                let dividend = -(BigInt::from(top) << 192usize) - u128::MAX;
                check_division(&mut heap, &dividend, &BigInt::from(divisor), true);
            }
        }
    }

    #[test]
    fn scalar_products_size_the_carry_before_gc() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        for limbs in [2usize, 3, 64] {
            let boundary = BigInt::from(1) << (limbs * 64);
            for factor in [2, 3, 10, 1 << 63, u64::MAX] {
                let limit = &boundary / factor;
                for wide in [&limit - 1u8, limit.clone(), &limit + 1u8] {
                    let scope = HandleScope::new(heap.handle_stack());
                    let x = BigIntValue::from_num(&mut heap, &wide).unwrap();
                    let x = scope.local(x.handle(), &heap);
                    let scalar = -BigInt::from(factor);
                    let y = BigIntValue::from_num(&mut heap, &scalar).unwrap();
                    let y = scope.local(y.handle(), &heap);
                    let expected = &wide * &scalar;
                    for (first, second) in [(&x, &y), (&y, &x)] {
                        let (a, b) = (reload(&heap, first), reload(&heap, second));
                        let result = mul(&mut heap, a, b, &mut no_roots).unwrap();
                        check_exact_result(&heap, result, &expected);
                    }
                }
            }
        }
    }

    #[test]
    fn scalar_identities_reuse_published_operands() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        let scope = HandleScope::new(heap.handle_stack());
        for (op, text, mask) in [
            (mul as Binary, "-35", "1"),
            (bitwise_and as Binary, "35", "255"),
            (bitwise_and as Binary, "-35", "-1"),
            (bitwise_or as Binary, "35", "3"),
            (bitwise_or as Binary, "-35", "1"),
        ] {
            let x = big(&mut heap, &scope, text);
            let y = big(&mut heap, &scope, mask);
            for (first, second) in [(&x, &y), (&y, &x)] {
                let (a, b) = (reload(&heap, first), reload(&heap, second));
                let result = op(&mut heap, a, b, &mut no_roots).unwrap();
                assert!(result.ptr_eq(reload(&heap, &x)));
            }
        }
    }

    #[test]
    fn one_word_masks_preserve_identity_and_cross_limb_carries() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        let ones = BigInt::from(u64::MAX);
        for bits in [64usize, 128, 192, 4096] {
            let power = BigInt::from(1) << bits;
            for (wide, mask) in [
                (power.clone(), BigInt::from(0)),
                (-&power, BigInt::from(1)),
                (-&power, BigInt::from(-1)),
                (&power - 1u8, BigInt::from(-1)),
                (-&power + 1u8, BigInt::from(-2)),
                (&power + 3u8, BigInt::from(1)),
                (&power + 7u8, -&ones),
                (-&power - 7u8, ones.clone()),
            ] {
                let scope = HandleScope::new(heap.handle_stack());
                let a = BigIntValue::from_num(&mut heap, &wide).unwrap();
                let a = scope.local(a.handle(), &heap);
                let b = BigIntValue::from_num(&mut heap, &mask).unwrap();
                let b = scope.local(b.handle(), &heap);
                for (op, expected) in [
                    (bitwise_and as Binary, &wide & &mask),
                    (bitwise_or as Binary, &wide | &mask),
                    (bitwise_xor as Binary, &wide ^ &mask),
                ] {
                    for (first, second) in [(&a, &b), (&b, &a)] {
                        let x = reload(&heap, first);
                        let y = reload(&heap, second);
                        let result = op(&mut heap, x, y, &mut no_roots).unwrap();
                        check_exact_result(&heap, result, &expected);
                        if wide.bits() > 64 && expected == wide {
                            assert!(result.ptr_eq(reload(&heap, &a)));
                        }
                        if wide.bits() > 64 && expected == mask {
                            assert!(result.ptr_eq(reload(&heap, &b)));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn additive_results_allocate_only_significant_words_after_gc() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        for limbs in [2usize, 3, 8, 64] {
            let boundary = BigInt::from(1) << (64 * limbs);
            for x in [
                &boundary - 1u8,
                boundary.clone(),
                &boundary + 1u8,
                -&boundary,
            ] {
                for up in [false, true] {
                    let input = BigIntValue::from_num(&mut heap, &x).unwrap();
                    let result = step(&mut heap, input, up).unwrap();
                    let expected = if up { &x + 1u8 } else { &x - 1u8 };
                    check_exact_result(&heap, result, &expected);
                }
            }
            let half = &boundary >> 1usize;
            for (x, y) in [
                (boundary.clone(), boundary.clone()),
                (boundary.clone(), &boundary - 1u8),
                (&boundary + 1u8, &boundary - 1u8),
                (&boundary + 5u8, &boundary + 17u8),
                (&half + 1u8, &half - 1u8),
                (&half - 1u8, half.clone()),
                (-&boundary, &boundary - (BigInt::from(1) << 181usize) + 1u8),
                (&boundary << 192usize, &boundary - 1u8),
            ] {
                let scope = HandleScope::new(heap.handle_stack());
                let left = BigIntValue::from_num(&mut heap, &x).unwrap();
                let left = scope.local(left.handle(), &heap);
                let right = BigIntValue::from_num(&mut heap, &y).unwrap();
                let right = scope.local(right.handle(), &heap);
                for (op, expected) in [(add as Binary, &x + &y), (sub as Binary, &x - &y)] {
                    let a = reload(&heap, &left);
                    let b = reload(&heap, &right);
                    let result = op(&mut heap, a, b, &mut no_roots).unwrap();
                    check_exact_result(&heap, result, &expected);
                }
            }
        }
    }

    #[test]
    fn shifts_allocate_only_the_significant_words_after_rounding() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        for width in [64usize, 128, 192, 256] {
            let limit = BigInt::from(1) << width;
            for count in [1usize, 63, 64, 65, 130] {
                let high = &limit - 1u8;
                for (source, right) in [
                    (-((&high << count) + 1u8), true),
                    (-((&high - 1u8) << count) - 1u8, true),
                    (-(&high << count), true),
                    (&high << count, true),
                    (&limit + 1u8, false),
                ] {
                    let expected = if right {
                        &source >> count
                    } else {
                        &source << count
                    };
                    let input = BigIntValue::from_num(&mut heap, &source).unwrap();
                    let result =
                        shift(&mut heap, input, right, Some(count), &mut no_roots).unwrap();
                    check_exact_result(&heap, result, &expected);
                }
            }
        }
    }

    #[test]
    fn bounded_powers_only_publish_significant_limbs_after_gc() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        for (base, powers) in [
            (BigInt::from(-3), [81u32, 255, 511, 512, 513]),
            (BigInt::from(10), [39, 127, 255, 256, 257]),
            (BigInt::from(u64::MAX), [3, 7, 15, 16, 17]),
            (-(BigInt::from(1) << 64usize) - 1u8, [3, 7, 14, 15, 16]),
            (BigInt::from(u128::MAX), [3, 5, 7, 8, 9]),
        ] {
            let scope = HandleScope::new(heap.handle_stack());
            let x = BigIntValue::from_num(&mut heap, &base).unwrap();
            let x = scope.local(x.handle(), &heap);
            for exponent in powers {
                let y = BigIntValue::from_u64(&mut heap, u64::from(exponent)).unwrap();
                let input = reload(&heap, &x);
                let result = pow(&mut heap, input, y, &mut no_roots).unwrap();
                check_exact_result(&heap, result, &base.pow(exponent));
            }
        }
    }

    #[test]
    fn power_of_two_and_square_paths_survive_moving_gc() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        let scope = HandleScope::new(heap.handle_stack());
        let one = big(&mut heap, &scope, "1");
        let two = big(&mut heap, &scope, "2");
        let three = big(&mut heap, &scope, "3");
        let limit = big(&mut heap, &scope, &MAX_BITS.to_string());
        assert!(matches!(
            apply(&mut heap, pow, &two, &limit),
            Err(OpError::TooBig)
        ));
        for bit in [63usize, 64, 129, 64 * digits::KARATSUBA_THRESHOLD] {
            let power = BigInt::from(-1) << bit;
            for n in [power.clone(), power - 1u8] {
                let x = big(&mut heap, &scope, &n.to_string());
                let square = &n * &n;
                assert_eq!(apply(&mut heap, mul, &x, &x).unwrap(), square);
                assert_eq!(apply(&mut heap, pow, &x, &two).unwrap(), square);
                assert_eq!(apply(&mut heap, pow, &x, &three).unwrap(), &square * &n);
                assert_eq!(apply(&mut heap, mul, &one, &x).unwrap(), n);
            }
        }
    }

    #[test]
    fn division_uses_truncation_and_the_dividend_sign_after_gc() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        for shift in [0usize, 3, 63, 64, 65, 127, 128, 129, 256, 4096] {
            let scope = HandleScope::new(heap.handle_stack());
            let divisor = BigInt::from(1) << shift;
            let large = (&divisor << 193usize) + (&divisor << 1usize) + 1u8;
            for (x, y) in [
                (&divisor + 3u8, &divisor + 1u8),
                (large.clone(), divisor.clone()),
                (&large + &divisor - 2u8, divisor.clone()),
                (&large - 1u8, divisor.clone()),
            ] {
                let mut root = |n: BigInt| {
                    let value = BigIntValue::from_num(&mut heap, &n).unwrap();
                    (n, scope.local(value.handle(), &heap))
                };
                let left = [-&x, x].map(&mut root);
                let right = [-&y, y].map(root);
                for (x, a) in &left {
                    for (y, b) in &right {
                        assert_eq!(apply(&mut heap, div, a, b).unwrap(), x / y);
                        assert_eq!(apply(&mut heap, rem, a, b).unwrap(), x % y);
                    }
                }
            }
        }
    }

    #[test]
    fn division_by_zero_and_size_limits() {
        let mut heap = heap();
        let scope = HandleScope::new(heap.handle_stack());
        let [one, zero, huge, two, minus, hundred] =
            ["1", "0", "1073741825", "2", "-1", "100"].map(|x| big(&mut heap, &scope, x));
        assert!(matches!(
            apply(&mut heap, div, &one, &zero),
            Err(OpError::DivisionByZero)
        ));
        assert!(matches!(
            apply(&mut heap, shl, &one, &huge),
            Err(OpError::TooBig)
        ));
        assert!(matches!(
            apply(&mut heap, pow, &two, &huge),
            Err(OpError::TooBig)
        ));
        assert!(matches!(
            apply(&mut heap, pow, &two, &minus),
            Err(OpError::NegativeExponent)
        ));
        for (exponent, expected) in [("18446744073709551616", 1), ("18446744073709551617", -1)] {
            let n = big(&mut heap, &scope, exponent);
            assert_eq!(
                apply(&mut heap, pow, &minus, &n).unwrap(),
                BigInt::from(expected)
            );
            assert!(matches!(
                apply(&mut heap, pow, &two, &n),
                Err(OpError::TooBig)
            ));
        }
        let neg_two = big(&mut heap, &scope, "-2");
        for n in [63, 64, 127, 128, 129] {
            let power = big(&mut heap, &scope, &n.to_string());
            assert_eq!(
                apply(&mut heap, pow, &neg_two, &power).unwrap(),
                BigInt::from(-2).pow(n)
            );
        }
        assert_eq!(
            apply(&mut heap, pow, &two, &hundred).unwrap(),
            BigInt::from(1) << 100
        );
    }

    fn check_clip(heap: &mut GcHeap, source: &Local<'_, BigIntBody>, value: &BigInt, bits: u64) {
        let modulus = BigInt::from(1) << bits;
        let mut unsigned = value % &modulus;
        if unsigned < BigInt::from(0) {
            unsigned += &modulus;
        }
        let signed = if bits > 0 && unsigned >= (&modulus >> 1usize) {
            &unsigned - &modulus
        } else {
            unsigned.clone()
        };
        let x = reload(heap, source);
        assert_eq!(
            as_uint_n(heap, bits, x).unwrap().to_num(heap),
            unsigned,
            "asUintN({bits}, {value})"
        );
        let x = reload(heap, source);
        assert_eq!(
            as_int_n(heap, bits, x).unwrap().to_num(heap),
            signed,
            "asIntN({bits}, {value})"
        );
    }

    #[test]
    fn clip_avoids_allocating_sign_extension_words() {
        let mut heap = heap();
        heap.set_gc_stress(1, false);
        for bits in [1u64, 64, 65, 127, 128, 129, 192, 193, 4096] {
            let modulus = BigInt::from(1) << bits;
            let half = &modulus >> 1usize;
            let scope = HandleScope::new(heap.handle_stack());
            let min = big(&mut heap, &scope, &(-&half).to_string());
            let input = reload(&heap, &min);
            let result = as_int_n(&mut heap, bits, input).unwrap();
            assert!(result.ptr_eq(reload(&heap, &min)));
            for delta in [
                BigInt::from(0),
                BigInt::from(1),
                BigInt::from(-1),
                &half - 1u8,
                half.clone(),
                &half + 1u8,
                BigInt::from(1) << 128usize,
                BigInt::from(-1) << 128usize,
            ] {
                for value in [&modulus + &delta, -&modulus - &delta] {
                    let source = big(&mut heap, &scope, &value.to_string());
                    check_clip(&mut heap, &source, &value, bits);
                }
            }
        }
        let mut words = [u64::MAX; 64];
        assert!(matches!(
            clip_plan::<true>(4096, false, &words),
            Ok(Clip::Scalar {
                negative: true,
                magnitude: 1
            })
        ));
        words[..2].fill(0);
        assert!(matches!(
            clip_plan::<true>(4096, false, &words),
            Ok(Clip::Words { len: 3, .. })
        ));
    }

    #[test]
    fn compare_to_f64_distinguishes_low_limbs_beyond_double_precision() {
        let mut heap = heap();
        for magnitude in [2f64.powi(64), 2f64.powi(521).next_up(), f64::MAX] {
            for number in [magnitude, -magnitude] {
                let exact = from_f64_integral(&mut heap, number).unwrap();
                assert!(equals_f64(&heap, exact, number));
                assert_eq!(exact.to_f64(&heap), number);
                let integer = exact.to_num(&heap);
                for delta in [-1i32, 1] {
                    let nearby = BigIntValue::from_num(&mut heap, &(&integer + delta)).unwrap();
                    assert_eq!(compare_to_f64(&heap, nearby, number), Some(delta.cmp(&0)));
                    assert!(!equals_f64(&heap, nearby, number));
                }
            }
        }
    }

    #[test]
    fn compare_to_f64_respects_fractional_tie_breaker() {
        let mut heap = heap();
        let two = BigIntValue::from_i32(&mut heap, 2).unwrap();
        assert_eq!(compare_to_f64(&heap, two, 2.5), Some(Ordering::Less));
        assert_eq!(compare_to_f64(&heap, two, 1.5), Some(Ordering::Greater));
        assert_eq!(compare_to_f64(&heap, two, 2.0), Some(Ordering::Equal));
        assert_eq!(compare_to_f64(&heap, two, f64::NAN), None);
        assert!(equals_f64(&heap, two, 2.0) && !equals_f64(&heap, two, 2.5));
        assert_eq!(compare_to_f64(&heap, two, f64::MAX), Some(Ordering::Less));
        let zero = BigIntValue::from_i32(&mut heap, 0).unwrap();
        assert_eq!(compare_to_f64(&heap, zero, -0.5), Some(Ordering::Greater));
    }
}
