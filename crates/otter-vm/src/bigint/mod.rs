//! Arbitrary-precision integer values (`Value::BigInt`).
//!
//! ECMAScript `BigInt` is a primitive distinct from `Number`: every
//! arithmetic operator that mixes a `Number` with a `BigInt` is a
//! spec-mandated `TypeError`, so `Value` carries its own `BigInt` family
//! whose payload is a [`BigIntValue`] handle.
//!
//! # Contents
//! - [`BigIntValue`] — `Copy` 4-byte handle wrapping [`BigIntHandle`]
//!   (`Gc<BigIntBody>`). Reads route through `&GcHeap`.
//! - [`ParsedInteger`] owns parsed limbs for comparison, native conversion
//!   or allocation of a GC body.
//! - [`gc_body`] — the GC body: sign, length, inline digits.
//! - [`digits`] — magnitude kernels writing into preallocated results.
//! - [`ops`] — the operators: each sizes, allocates and fills its result.
//! - [`parse`] reads digit strings into owned magnitudes.
//! - [`crate::bootstrap_bigint`] installs BigInt prototype methods.
//! - [`render`] formats borrowed limbs directly for powers of two and
//!   common decimal widths.
//!
//! # Invariants
//! - The wrapper holds **only** the GC handle (4 bytes, `Copy`); bodies own
//!   no memory outside the heap and are immutable once published.
//! - Parsing borrows Latin-1 or UTF-16 directly and uses inline limbs or
//!   one spill buffer. `num_bigint` handles
//!   general radix rendering, conversions for embedders and large products.
//! - `Number` and `BigInt` are never equal under `===`. Loose equality
//!   across the two kinds checks numeric value.
//!
//! # Spec references
//! - ECMA-262 §6.1.6.2 (BigInt type).

use crate::heap_read::CurrentPayload as _;
use num_bigint::{BigInt, Sign};
use serde::{Deserialize, Serialize};

pub mod digits;
pub mod gc_body;
pub mod ops;
mod parse;
mod render;

pub use gc_body::{BIG_INT_BODY_TYPE_TAG, BigIntBody, BigIntHandle};

/// Heap handle for [`crate::Value::BigInt`].
///
/// `PartialEq` / `Eq` / `Hash` are **handle** identity. Spec `===` /
/// `SameValue` for BigInts is numeric equality, served by
/// [`BigIntValue::numeric_eq`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BigIntValue {
    inner: BigIntHandle,
}

#[forbid(unsafe_code)]
impl BigIntValue {
    /// A BigInt with the given sign and magnitude digits (least significant
    /// first; leading zeros allowed).
    ///
    /// # Errors
    /// Surfaces [`otter_gc::OutOfMemory`].
    pub fn from_magnitude(
        heap: &mut otter_gc::GcHeap,
        negative: bool,
        magnitude: &[u64],
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Self::from_magnitude_with_roots(heap, negative, magnitude, &mut gc_body::no_roots)
    }

    /// [`Self::from_magnitude`] publishing the caller's live `roots` to a
    /// collection the allocation triggers.
    pub(crate) fn from_magnitude_with_roots(
        heap: &mut otter_gc::GcHeap,
        negative: bool,
        magnitude: &[u64],
        roots: &mut otter_gc::heap::PendingRoots<'_>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let len = digits::significant_len(magnitude);
        gc_body::alloc_digits(heap, len, [], roots, |[], digits| {
            digits.copy_from_slice(&magnitude[..len]);
            negative
        })
        .map(Self::from_handle)
    }

    /// Convert from a small integer.
    ///
    /// # Errors
    /// Surfaces [`otter_gc::OutOfMemory`].
    pub fn from_i32(heap: &mut otter_gc::GcHeap, n: i32) -> Result<Self, otter_gc::OutOfMemory> {
        Self::from_i64(heap, i64::from(n))
    }

    /// Convert from a signed 64-bit integer.
    ///
    /// # Errors
    /// Surfaces [`otter_gc::OutOfMemory`].
    pub fn from_i64(heap: &mut otter_gc::GcHeap, n: i64) -> Result<Self, otter_gc::OutOfMemory> {
        Self::from_magnitude(heap, n < 0, &[n.unsigned_abs()])
    }

    /// Convert from an unsigned 64-bit integer.
    ///
    /// # Errors
    /// Surfaces [`otter_gc::OutOfMemory`].
    pub fn from_u64(heap: &mut otter_gc::GcHeap, n: u64) -> Result<Self, otter_gc::OutOfMemory> {
        Self::from_magnitude(heap, false, &[n])
    }

    /// Convert from a 128-bit signed integer (Temporal epoch nanoseconds).
    ///
    /// # Errors
    /// Surfaces [`otter_gc::OutOfMemory`].
    pub fn from_i128(heap: &mut otter_gc::GcHeap, n: i128) -> Result<Self, otter_gc::OutOfMemory> {
        Self::from_pair(heap, n < 0, n.unsigned_abs(), &mut gc_body::no_roots)
    }

    /// A scalar result needs at most two limbs. Neither input handle needs
    /// reloading after admission, but the caller's other roots remain live.
    #[inline]
    fn from_pair(
        heap: &mut otter_gc::GcHeap,
        negative: bool,
        magnitude: u128,
        roots: &mut otter_gc::heap::PendingRoots<'_>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let low = magnitude as u64;
        let high = (magnitude >> 64) as u64;
        let count = usize::from(magnitude != 0) + usize::from(high != 0);
        gc_body::alloc_digits(heap, count, [], roots, |[], words| {
            if let Some((first, rest)) = words.split_first_mut() {
                *first = low;
                if let Some(second) = rest.first_mut() {
                    *second = high;
                }
            }
            negative
        })
        .map(Self::from_handle)
    }

    /// Copy a `num_bigint` value onto the GC heap.
    ///
    /// # Errors
    /// Surfaces [`otter_gc::OutOfMemory`].
    pub fn from_num(
        heap: &mut otter_gc::GcHeap,
        value: &BigInt,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Self::from_num_with_roots(heap, value, &mut gc_body::no_roots)
    }

    /// Stream canonical limbs into the final allocation without a scratch copy.
    fn from_num_with_roots(
        heap: &mut otter_gc::GcHeap,
        value: &BigInt,
        roots: &mut otter_gc::heap::PendingRoots<'_>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let magnitude = value.iter_u64_digits();
        gc_body::alloc_digits(heap, magnitude.len(), [], roots, |[], out| {
            for (dst, word) in out.iter_mut().zip(magnitude) {
                *dst = word;
            }
            value.sign() == Sign::Minus
        })
        .map(Self::from_handle)
    }

    /// Parse a decimal-integer literal (no `n` suffix). Returns `None` when
    /// the string isn't a syntactically valid BigInt; returns `Some(Err(_))`
    /// when body allocation fails.
    pub fn from_decimal(
        heap: &mut otter_gc::GcHeap,
        text: &str,
    ) -> Option<Result<Self, otter_gc::OutOfMemory>> {
        // Native text is independent of the GC heap, so a scalar can
        // proceed directly to allocation without a staged parse result.
        let (negative, digits) = ParsedInteger::decimal_parts(text.as_bytes());
        if digits.is_empty() {
            return None;
        }
        if ParsedInteger::fits_decimal(digits) {
            let n = ParsedInteger::decimal_scalar(digits)?;
            return Some(Self::from_pair(heap, negative, n, &mut gc_body::no_roots));
        }
        ParsedInteger::parse(digits, 10, negative)
            .as_ref()
            .map(|n| n.allocate(heap))
    }

    /// Run `f` over the sign and significant magnitude digits.
    #[inline]
    pub fn read<R>(self, heap: &otter_gc::GcHeap, f: impl FnOnce(bool, &[u64]) -> R) -> R {
        crate::heap_read::inspect(heap, self.inner, |pin| {
            gc_body::read_digits(pin, |n| f(n.negative, n.digits))
        })
    }

    #[inline]
    fn sign_len(self, heap: &otter_gc::GcHeap) -> (bool, usize) {
        heap.read_payload(self.inner, BigIntBody::sign_len)
    }

    /// Copy the value out as a `num_bigint` integer.
    #[must_use]
    pub fn to_num(self, heap: &otter_gc::GcHeap) -> BigInt {
        self.read(heap, |negative, magnitude| {
            let sign = if negative { Sign::Minus } else { Sign::Plus };
            BigInt::from_biguint(sign, digits::to_biguint(magnitude))
        })
    }

    /// `true` when the value is negative.
    #[inline]
    #[must_use]
    pub fn is_negative(self, heap: &otter_gc::GcHeap) -> bool {
        self.sign_len(heap).0
    }

    /// `true` iff the value is exactly zero.
    #[inline]
    #[must_use]
    pub fn is_zero(self, heap: &otter_gc::GcHeap) -> bool {
        self.sign_len(heap).1 == 0
    }

    /// `BigInt.asUintN(64, value)` as a native integer: the low 64 bits of
    /// the two's-complement value (ToBigUint64).
    #[must_use]
    pub fn to_u64_wrapping(self, heap: &otter_gc::GcHeap) -> u64 {
        self.read(heap, |negative, magnitude| {
            let low = magnitude.first().copied().unwrap_or(0);
            if negative { low.wrapping_neg() } else { low }
        })
    }

    /// `BigInt.asIntN(64, value)` as a native integer (ToBigInt64).
    #[must_use]
    pub fn to_i64_wrapping(self, heap: &otter_gc::GcHeap) -> i64 {
        self.to_u64_wrapping(heap) as i64
    }

    /// The value as an `i128`, or `None` past its range.
    #[must_use]
    pub fn to_i128(self, heap: &otter_gc::GcHeap) -> Option<i128> {
        self.read(heap, signed_i128)
    }

    /// §21.2.5 Number(value): the nearest double, ties to even.
    #[must_use]
    pub fn to_f64(self, heap: &otter_gc::GcHeap) -> f64 {
        self.read(heap, |negative, magnitude| {
            let value = match *magnitude {
                [] => 0.0,
                [low] => low as f64,
                _ if magnitude.len() > 16 => f64::INFINITY,
                [ref tail @ .., low, high] => {
                    // The top two limbs contain at least 65 significant bits.
                    // Fold any discarded fraction into a sticky bit below the
                    // rounding position before the single integer-to-f64 cast.
                    let sticky = tail.iter().any(|&word| word != 0);
                    let top = (u128::from(high) << 64) | u128::from(low) | u128::from(sticky);
                    let scale = f64::from_bits((1023 + 64 * tail.len() as u64) << 52);
                    top as f64 * scale
                }
            };
            if negative { -value } else { value }
        })
    }

    /// Spec rendering in `radix` (2..=36), without a trailing `n`.
    #[must_use]
    pub fn to_string_radix(self, heap: &otter_gc::GcHeap, radix: u32) -> String {
        self.read(heap, |negative, magnitude| {
            render::radix(negative, magnitude, radix)
        })
    }

    /// Decimal rendering without a trailing `n` (`ToString`, display,
    /// JSON diagnostics).
    #[must_use]
    pub fn to_decimal_string(self, heap: &otter_gc::GcHeap) -> String {
        self.to_string_radix(heap, 10)
    }

    /// Spec `===` / SameValue for two BigInts: numeric equality.
    #[must_use]
    pub fn numeric_eq(self, other: Self, heap: &otter_gc::GcHeap) -> bool {
        self.compare(other, heap).is_eq()
    }

    /// Numeric three-way comparison.
    #[must_use]
    pub fn compare(self, other: Self, heap: &otter_gc::GcHeap) -> std::cmp::Ordering {
        if self.ptr_eq(other) {
            return std::cmp::Ordering::Equal;
        }
        self.read(heap, |an, a| {
            other.read(heap, |bn, b| compare_signed(an, a, bn, b))
        })
    }

    /// Compare with StringToBigInt without allocating a second GC cell.
    pub(crate) fn compare_string(
        self,
        other: crate::string::JsString,
        heap: &otter_gc::GcHeap,
    ) -> Option<std::cmp::Ordering> {
        let parsed = ParsedInteger::from_string(other, heap);
        let parsed = parsed.as_ref()?;
        Some(self.read(heap, |an, a| {
            parsed.read(|bn, b| compare_signed(an, a, bn, b))
        }))
    }

    /// A hash of the numeric value: equal BigInts hash equally.
    #[must_use]
    pub fn content_hash(self, heap: &otter_gc::GcHeap) -> u64 {
        self.read(heap, |negative, magnitude| {
            magnitude.iter().fold(u64::from(negative), |hash, &digit| {
                (hash.rotate_left(5) ^ digit).wrapping_mul(0x517c_c1b7_2722_0a95)
            })
        })
    }

    /// Raw GC handle — used by tracing and write barriers.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn handle(self) -> BigIntHandle {
        self.inner
    }

    /// Trace this wrapper's body handle as a GC slot so a moving collector
    /// rewrites it in place, where a `BigIntValue` is stored outside a
    /// `Value` (a BigInt wrapper's `[[BigIntData]]`, a collection key).
    pub(crate) fn trace_handle_slot(&mut self, visitor: &mut otter_gc::BodyTracer<'_>) {
        visitor.handle(&mut self.inner);
    }

    /// Rebuild a [`BigIntValue`] from a pre-existing [`BigIntHandle`].
    #[inline]
    #[must_use]
    pub fn from_handle(handle: BigIntHandle) -> Self {
        Self { inner: handle }
    }

    /// Identity comparison — handle equality. For spec-correct numeric
    /// equality use [`BigIntValue::numeric_eq`].
    #[must_use]
    pub fn ptr_eq(self, other: Self) -> bool {
        self.inner == other.inner
    }
}

fn signed_i128(negative: bool, magnitude: &[u64]) -> Option<i128> {
    let magnitude = match *magnitude {
        [] => 0u128,
        [low] => u128::from(low),
        [low, high] => u128::from(low) | (u128::from(high) << 64),
        _ => return None,
    };
    if negative {
        0i128.checked_sub_unsigned(magnitude)
    } else {
        i128::try_from(magnitude).ok()
    }
}

#[inline]
fn compare_signed(an: bool, a: &[u64], bn: bool, b: &[u64]) -> std::cmp::Ordering {
    match (an, bn) {
        (false, true) => std::cmp::Ordering::Greater,
        (true, false) => std::cmp::Ordering::Less,
        (false, false) => digits::compare(a, b),
        (true, true) => digits::compare(b, a),
    }
}

/// Narrow one code unit on demand. Every recognized digit and prefix
/// is ASCII, so an out-of-range unit can safely map to an invalid byte.
trait DigitUnit: Copy {
    fn digit_byte(self) -> u8;
}

impl DigitUnit for u8 {
    #[inline]
    fn digit_byte(self) -> u8 {
        self
    }
}

impl DigitUnit for u16 {
    #[inline]
    fn digit_byte(self) -> u8 {
        u8::try_from(self).unwrap_or(u8::MAX)
    }
}

/// A parsed integer outlives the borrowed source. Short inputs need no
/// temporary allocation, even when the source is a moving JS string.
pub(crate) enum ParsedInteger {
    Scalar {
        negative: bool,
        magnitude: u128,
    },
    Inline {
        negative: bool,
        words: [u64; INLINE_WORDS],
        len: usize,
    },
    Spill {
        negative: bool,
        words: Vec<u64>,
    },
}

// Each 19-digit chunk adds at most one limb. Seventeen chunks cover
// all 1024-bit inputs, including the 309-digit upper end.
const INLINE_WORDS: usize = 17;
const DECIMAL_BASE: u128 = 10_000_000_000_000_000_000;

#[forbid(unsafe_code)]
impl ParsedInteger {
    const ZERO: Self = Self::Scalar {
        negative: false,
        magnitude: 0,
    };

    #[inline]
    fn decimal_parts<T: DigitUnit>(input: &[T]) -> (bool, &[T]) {
        match input.first().map(|unit| unit.digit_byte()) {
            Some(b'-') => (true, &input[1..]),
            Some(b'+') => (false, &input[1..]),
            _ => (false, input),
        }
    }

    #[inline]
    fn fits_decimal(digits: &[impl DigitUnit]) -> bool {
        const MAX_DECIMAL: &[u8] = b"340282366920938463463374607431768211455";
        digits.len() < MAX_DECIMAL.len()
            || (digits.len() == MAX_DECIMAL.len()
                && digits
                    .iter()
                    .map(|unit| unit.digit_byte())
                    .cmp(MAX_DECIMAL.iter().copied())
                    .is_le())
    }

    fn decimal(input: &[impl DigitUnit]) -> Option<Self> {
        let (negative, body) = Self::decimal_parts(input);
        Self::parse(body, 10, negative)
    }

    /// Only decimal accepts a sign, already consumed by `decimal`. Drop
    /// zero padding before selecting a parser so long zero runs stay scalar.
    fn parse(body: &[impl DigitUnit], radix: u32, negative: bool) -> Option<Self> {
        if body.is_empty() {
            return None;
        }
        let Some(first) = body.iter().position(|unit| unit.digit_byte() != b'0') else {
            return Some(Self::ZERO);
        };
        let digits = &body[first..];
        if radix == 10 {
            return if Self::fits_decimal(digits) {
                Some(Self::Scalar {
                    negative,
                    magnitude: Self::decimal_scalar(digits)?,
                })
            } else {
                Self::decimal_words(digits, negative)
            };
        }
        // A 43-digit octal literal fits if its first digit uses at most two bits.
        let (bits, fits) = match radix {
            2 => (1, digits.len() <= 128),
            8 => (
                3,
                digits.len() < 43 || (digits.len() == 43 && digits[0].digit_byte() <= b'3'),
            ),
            16 => (4, digits.len() <= 32),
            _ => unreachable!("integer literal radix"),
        };
        if fits {
            let magnitude = digits.iter().try_fold(0u128, |acc, unit| {
                Some((acc << bits) | Self::packed_digit(unit.digit_byte(), bits)?)
            })?;
            return Some(Self::Scalar {
                negative,
                magnitude,
            });
        }
        let len = digits.len().checked_mul(bits)?.div_ceil(64);
        Self::words(len, negative, |words| {
            Self::packed_words(digits, bits, words)
        })
    }

    /// The parser writes into the final scratch span. A spilled result owns
    /// one contiguous buffer until its limbs have been copied to the heap.
    fn words(
        capacity: usize,
        negative: bool,
        fill: impl FnOnce(&mut [u64]) -> Option<usize>,
    ) -> Option<Self> {
        if capacity <= INLINE_WORDS {
            let mut words = [0; INLINE_WORDS];
            let len = fill(&mut words[..capacity])?;
            Some(Self::Inline {
                negative,
                words,
                len,
            })
        } else {
            let mut words = vec![0; capacity];
            let len = fill(&mut words)?;
            words.truncate(len);
            Some(Self::Spill { negative, words })
        }
    }

    #[inline]
    fn packed_digit(byte: u8, bits: usize) -> Option<u128> {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' | b'A'..=b'F' => byte.to_ascii_lowercase() - b'a' + 10,
            _ => return None,
        };
        (digit < 1 << bits).then_some(u128::from(digit))
    }

    /// Pack the input from its least significant digit. The accumulator
    /// retains up to two octal bits when a digit crosses a word boundary.
    fn packed_words(digits: &[impl DigitUnit], bits: usize, words: &mut [u64]) -> Option<usize> {
        let mut acc = 0u128;
        let mut used = 0;
        let mut len = 0;
        for &byte in digits.iter().rev() {
            acc |= Self::packed_digit(byte.digit_byte(), bits)? << used;
            used += bits;
            if used >= 64 {
                words[len] = acc as u64;
                len += 1;
                acc >>= 64;
                used -= 64;
            }
        }
        if acc != 0 {
            words[len] = acc as u64;
            len += 1;
        }
        Some(len)
    }

    /// A group fits u64 even when all 19 digits are nines.
    #[inline]
    fn group(bytes: &[impl DigitUnit]) -> Option<u128> {
        debug_assert!(bytes.len() <= 19);
        bytes
            .iter()
            .try_fold(0u64, |value, &byte| {
                let digit = byte.digit_byte().wrapping_sub(b'0');
                (digit < 10).then(|| value * 10 + u64::from(digit))
            })
            .map(u128::from)
    }

    /// The length and lexical bound above prove the final magnitude fits.
    #[inline]
    fn decimal_scalar(digits: &[impl DigitUnit]) -> Option<u128> {
        if digits.len() <= 19 {
            return Self::group(digits);
        }
        let (high, low) = digits.split_at(digits.len() - 19);
        let prefix = if high.len() == 20 {
            Self::group(&high[..1])? * DECIMAL_BASE + Self::group(&high[1..])?
        } else {
            Self::group(high)?
        };
        Some(prefix * DECIMAL_BASE + Self::group(low)?)
    }

    /// Accumulate base 10^19 directly into little-endian binary limbs.
    /// The carry is less than the base, so each multiply-add fits u128.
    fn decimal_words(digits: &[impl DigitUnit], negative: bool) -> Option<Self> {
        let mut chunks = digits.rchunks(19).rev();
        let capacity = chunks.len();
        if capacity <= INLINE_WORDS {
            // Bounded inputs can consume groups as they are decoded.
            let mut words = [0; INLINE_WORDS];
            words[0] = Self::group(chunks.next()?)? as u64;
            let mut len = 1;
            for chunk in chunks {
                len = Self::append_group(&mut words, len, Self::group(chunk)?);
            }
            return Some(Self::Inline {
                negative,
                words,
                len,
            });
        }
        // Decode all groups before unbounded multiplication. A malformed
        // trailing digit must fail in linear time even for very long inputs.
        let mut words = Vec::with_capacity(capacity);
        for chunk in chunks {
            words.push(Self::group(chunk)? as u64);
        }
        let mut len = 1;
        for next in 1..capacity {
            // After consuming n groups the result uses at most n words,
            // so it can never overwrite the next unread group.
            let group = u128::from(words[next]);
            len = Self::append_group(&mut words, len, group);
        }
        words.truncate(len);
        Some(Self::Spill { negative, words })
    }

    #[inline]
    fn append_group(words: &mut [u64], mut len: usize, mut carry: u128) -> usize {
        for word in &mut words[..len] {
            let sum = u128::from(*word) * DECIMAL_BASE + carry;
            *word = sum as u64;
            carry = sum >> 64;
        }
        if carry != 0 {
            words[len] = carry as u64;
            len += 1;
        }
        len
    }

    /// Borrow normalized words. Scalar magnitudes remain on the stack.
    #[inline]
    fn read<R>(&self, f: impl FnOnce(bool, &[u64]) -> R) -> R {
        match self {
            Self::Scalar {
                negative,
                magnitude,
            } => {
                let words = [*magnitude as u64, (*magnitude >> 64) as u64];
                let len = usize::from(*magnitude != 0) + usize::from(words[1] != 0);
                f(*negative && len != 0, &words[..len])
            }
            Self::Inline {
                negative,
                words,
                len,
            } => f(*negative, &words[..*len]),
            Self::Spill { negative, words } => f(*negative, words),
        }
    }

    pub(crate) fn to_i128(&self) -> Option<i128> {
        self.read(signed_i128)
    }

    pub(crate) fn allocate(
        &self,
        heap: &mut otter_gc::GcHeap,
    ) -> Result<BigIntValue, otter_gc::OutOfMemory> {
        match self {
            Self::Scalar {
                negative,
                magnitude,
            } => BigIntValue::from_pair(heap, *negative, *magnitude, &mut gc_body::no_roots),
            Self::Inline {
                negative,
                words,
                len,
            } => BigIntValue::from_magnitude(heap, *negative, &words[..*len]),
            Self::Spill { negative, words } => BigIntValue::from_magnitude(heap, *negative, words),
        }
    }
}

// `Serialize` only needs an identifier — the value model's serde
// path is debug-only and the matching `Deserialize` is intentionally
// unimplemented (see below). Production bytecode reaches BigInt
// constants through the dedicated `Constant::BigInt { decimal:
// String }` variant rather than this impl.
impl Serialize for BigIntValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(self.inner.offset())
    }
}

/// Deserialization is intentionally unimplemented: reconstructing a
/// `BigIntValue` requires both the underlying numeric payload and a
/// live `GcHeap` to allocate the body, neither of which serde's
/// stateless `Deserialize` API can supply. Callers must use
/// `BigIntValue::from_decimal(heap, text)` directly.
impl<'de> Deserialize<'de> for BigIntValue {
    fn deserialize<D: serde::Deserializer<'de>>(_deserializer: D) -> Result<Self, D::Error> {
        Err(serde::de::Error::custom(
            "BigIntValue cannot be deserialised without a GcHeap; use \
             BigIntValue::from_decimal(heap, text) at the call site instead",
        ))
    }
}

/// Test operands are rooted once and reloaded before each operation.
#[cfg(test)]
fn reload(heap: &otter_gc::GcHeap, source: &otter_gc::Local<'_, BigIntBody>) -> BigIntValue {
    BigIntValue::from_handle(
        crate::Value::from_local(heap, source)
            .as_big_int_gc()
            .unwrap(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_heap() -> otter_gc::GcHeap {
        otter_gc::GcHeap::new().expect("gc heap")
    }

    #[test]
    fn from_decimal_round_trips() {
        let mut heap = fresh_heap();
        for invalid in ["", "1_2", "-+1", "++1", "+", "--1"] {
            assert!(BigIntValue::from_decimal(&mut heap, invalid).is_none());
        }
        for text in [
            "9007199254740993",
            "9999999999999999999",
            "-10000000000000000000",
            "99999999999999999999999999999999999999",
            "100000000000000000000000000000000000000",
            "340282366920938463463374607431768211455",
            "340282366920938463463374607431768211456",
            "-340282366920938463463374607431768211455",
            "-170141183460469231731687303715884105728",
            "170141183460469231731687303715884105727",
            "170141183460469231731687303715884105728",
            "-340282366920938463463374607431768211457",
            "0",
        ] {
            let v = BigIntValue::from_decimal(&mut heap, text).unwrap().unwrap();
            assert_eq!(v.to_decimal_string(&heap), text);
        }
    }

    #[test]
    fn decimal_groups_match_reference_at_carry_and_spill_boundaries() {
        let mut heap = fresh_heap();
        for len in [
            39, 40, 56, 57, 58, 76, 77, 152, 153, 304, 305, 308, 309, 323, 324, 342, 1024, 4096,
        ] {
            for text in [
                "9".repeat(len),
                format!("-1{}", "0".repeat(len - 1)),
                format!(
                    "+000{}",
                    &"6725089031045678901".repeat(len.div_ceil(19))[..len]
                ),
            ] {
                let expected = text.parse::<BigInt>().unwrap();
                let parsed = ParsedInteger::decimal(text.as_bytes()).unwrap();
                assert_eq!(
                    matches!(parsed, ParsedInteger::Inline { .. }),
                    expected.bits() > 128 && len <= 19 * INLINE_WORDS,
                    "{text}"
                );
                let value = parsed.allocate(&mut heap).unwrap();
                assert_eq!(value.to_num(&heap), expected, "{text}");
                assert_eq!(
                    value.to_decimal_string(&heap),
                    expected.to_string(),
                    "{text}"
                );
            }
        }
        let mut invalid = [b'9'; 4096];
        for pos in [1, 18, 19, 20, 37, 38, 39, 304, 322, 323, 4095] {
            for byte in [b'_', b'+', b'-', 0x80] {
                invalid[pos] = byte;
                assert!(ParsedInteger::decimal(&invalid).is_none());
                if pos < 19 * INLINE_WORDS {
                    assert!(ParsedInteger::decimal(&invalid[..19 * INLINE_WORDS]).is_none());
                }
            }
            invalid[pos] = b'9';
        }
    }

    #[test]
    fn render_matches_reference_across_limb_boundaries() {
        let mut heap = fresh_heap();
        for words in [
            &[u64::MAX][..],
            &[0, 1],
            &[0x0102_0304_0506_0708, 0, 0x0100],
            &[u64::MAX, u64::MAX],
            &[1, 0, 0xfedc_ba98_7654_3210],
        ] {
            for negative in [false, true] {
                let v = BigIntValue::from_magnitude(&mut heap, negative, words).unwrap();
                let reference = v.to_num(&heap);
                for radix in 2..=36 {
                    assert_eq!(
                        v.to_string_radix(&heap, radix),
                        reference.to_str_radix(radix)
                    );
                }
            }
        }
    }

    #[test]
    fn number_rounds_ties_and_sticky_bits_at_binary_boundaries() {
        let mut heap = fresh_heap();
        // At 2^128 one ulp is 2^76, so the half-way bit lives in limb 1.
        let base = 2f64.powi(128);
        let ulp = 2f64.powi(76);
        for (words, expected) in [
            (&[0, 1 << 11, 1][..], base),
            (&[1, 1 << 11, 1], base + ulp),
            (&[0, 3 << 11, 1], base + 2.0 * ulp),
            (&[u64::MAX; 16], f64::INFINITY),
            (&[1; 17], f64::INFINITY),
        ] {
            for negative in [false, true] {
                let v = BigIntValue::from_magnitude(&mut heap, negative, words).unwrap();
                assert_eq!(v.to_f64(&heap), if negative { -expected } else { expected });
            }
        }
    }

    #[test]
    fn number_rounding_matches_decimal_conversion_at_precision_and_overflow_edges() {
        let mut heap = fresh_heap();
        let overflow = (BigInt::from(1) << 1024usize) - (BigInt::from(1) << 970usize);
        let ties = [53usize, 63, 64, 127, 128, 192, 255, 511, 1023]
            .map(|bit| (BigInt::from(1) << bit) + (BigInt::from(1) << (bit - 53)));
        for halfway in ties.into_iter().chain([overflow]) {
            for n in [&halfway - 1u8, halfway.clone(), &halfway + 1u8] {
                for signed in [-&n, n] {
                    let value = BigIntValue::from_num(&mut heap, &signed).unwrap();
                    let expected = signed.to_string().parse::<f64>().unwrap();
                    assert_eq!(value.to_f64(&heap).to_bits(), expected.to_bits());
                }
            }
        }
    }

    #[test]
    fn numeric_eq_compares_value_not_handle() {
        let mut heap = fresh_heap();
        use crate::heap_read::RootCurrent as _;
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let first = BigIntValue::from_i32(&mut heap, 42).unwrap();
        let root = scope.local(first.handle(), &heap);
        let b = BigIntValue::from_i32(&mut heap, 42).unwrap();
        let a = reload(&heap, &root);
        assert!(a.numeric_eq(b, &heap));
        assert!(!a.ptr_eq(b));
        assert_eq!(a.content_hash(&heap), b.content_hash(&heap));
    }

    #[test]
    fn rejects_invalid_literal() {
        let mut heap = fresh_heap();
        assert!(BigIntValue::from_decimal(&mut heap, "12.3").is_none());
        assert!(BigIntValue::from_decimal(&mut heap, "abc").is_none());
    }

    #[test]
    fn sign_zero_and_wrapping_reads() {
        let mut heap = fresh_heap();
        let zero = BigIntValue::from_i32(&mut heap, 0).unwrap();
        assert!(zero.is_zero(&heap) && !zero.is_negative(&heap));
        let neg = BigIntValue::from_i32(&mut heap, -7).unwrap();
        assert!(neg.is_negative(&heap));
        assert_eq!(neg.to_u64_wrapping(&heap), (-7i64) as u64);
        assert_eq!(neg.to_i128(&heap), Some(-7));
        assert_eq!(neg.to_string_radix(&heap, 2), "-111");
    }
}
