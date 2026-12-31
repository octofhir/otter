//! Magnitude kernels over little-endian `u64` digit spans.
//!
//! An operation sizes its result, allocates it once, and a kernel writes the
//! digits straight into it. Kernels read borrowed spans and write a
//! caller-provided output span, so they never allocate a result of their own.
//!
//! # Contents
//! - [`significant_len`], [`compare`] over normalized spans.
//! - [`sum_len`], [`difference`]: size sums and differences before allocation.
//! - [`add`], [`sub`]: additive kernels.
//! - [`mul_digit_len`], [`mul_digit`]: exact scalar multiplication.
//! - [`mul_zeroed`], [`square_zeroed`]: schoolbook below [`KARATSUBA_THRESHOLD`], `num_bigint`'s
//!   Karatsuba / Toom-3 above it.
//! - [`pow_bounded`] computes a power using two caller-owned buffers.
//! - [`div_digit`] handles one-word divisors. [`div_knuth`] handles longer
//!   divisors using Knuth's algorithm D.
//! - [`shl_zeroed`], [`shr_truncated`], [`shift_loses_bits`]: bit shifts.
//! - [`and`], [`or`], [`xor`]: bitwise kernels over magnitudes;
//!   [`super::ops`] maps two's-complement semantics onto them.
//! - [`IntegralMagnitude`] represents an integral double with at most two
//!   significant words and implicit zero words.
//!
//! # Invariants
//! - Input spans are normalized (no leading zero digit) unless a kernel
//!   says otherwise.
//! - Kernels overwrite their documented output span. Kernels ending in
//!   `_zeroed` require a fresh zeroed GC tail so they can accumulate into
//!   it directly or leave zero words untouched.
//!
//! # See also
//! - [`super::ops`] sizes and allocates results and applies signs.

#![forbid(unsafe_code)]

use std::cmp::Ordering;

use num_bigint::BigUint;
use smallvec::SmallVec;

/// Digit count at which both factors take `num_bigint`'s sub-quadratic
/// multiplication instead of the schoolbook loop.
pub(crate) const KARATSUBA_THRESHOLD: usize = 34;

/// Digits of `d` up to and including its most significant non-zero digit.
#[inline]
#[must_use]
pub(crate) fn significant_len(d: &[u64]) -> usize {
    d.iter()
        .rposition(|&digit| digit != 0)
        .map_or(0, |top| top + 1)
}

/// Magnitude comparison of two normalized spans.
#[inline]
#[must_use]
pub(crate) fn compare(a: &[u64], b: &[u64]) -> Ordering {
    a.len()
        .cmp(&b.len())
        .then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

/// The first high pair whose sum differs from MAX decides the final
/// carry. Equal-to-MAX pairs propagate the carry from below.
pub(super) fn sum_len(a: &[u64], b: &[u64]) -> usize {
    let width = a.len().max(b.len());
    for i in (0..width).rev() {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        if x != !y {
            return width + usize::from(x > !y);
        }
    }
    width
}

/// Compare normalized magnitudes and count the significant words of
/// their absolute difference. Equal high words cancel before subtraction.
pub(super) fn difference(a: &[u64], b: &[u64]) -> (Ordering, usize) {
    let mut len = a.len().max(b.len());
    while len > 0 {
        let x = a.get(len - 1).copied().unwrap_or(0);
        let y = b.get(len - 1).copied().unwrap_or(0);
        let order = x.cmp(&y);
        if order == Ordering::Equal {
            len -= 1;
            continue;
        }
        if x.abs_diff(y) == 1 {
            let (large, small) = if x > y { (a, b) } else { (b, a) };
            // A unit difference can vanish on borrow. Each lower 0 - MAX
            // consumes that unit and leaves a unit one word further down.
            while len > 1 && large[len - 2] == 0 && small.get(len - 2) == Some(&u64::MAX) {
                len -= 1;
            }
            for i in (0..len - 1).rev() {
                let lower = small.get(i).copied().unwrap_or(0);
                if large[i] != lower {
                    return (order, len - usize::from(large[i] < lower));
                }
            }
        }
        return (order, len);
    }
    (Ordering::Equal, 0)
}

/// Write a sum into its significant words or a full carry-sized tail.
pub(crate) fn add(a: &[u64], b: &[u64], out: &mut [u64]) {
    let (a, b) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let (low, high) = a.split_at(b.len());
    let mut carry = false;
    for ((slot, &x), &y) in out.iter_mut().zip(low).zip(b) {
        (*slot, carry) = x.carrying_add(y, carry);
    }
    for (slot, &x) in out[b.len()..].iter_mut().zip(high) {
        (*slot, carry) = x.overflowing_add(u64::from(carry));
    }
    if let Some(top) = out.get_mut(a.len()) {
        *top = u64::from(carry);
    } else {
        debug_assert!(!carry);
    }
}

/// Write the low words of `a - b` for `a >= b`. When high words cancel,
/// a final borrow into the omitted prefix is intentional.
pub(crate) fn sub(a: &[u64], b: &[u64], out: &mut [u64]) {
    let (low, high) = a[..out.len()].split_at(b.len().min(out.len()));
    let mut borrow = false;
    for ((slot, &x), &y) in out.iter_mut().zip(low).zip(b) {
        (*slot, borrow) = x.borrowing_sub(y, borrow);
    }
    for (slot, &x) in out[low.len()..].iter_mut().zip(high) {
        (*slot, borrow) = x.overflowing_sub(u64::from(borrow));
    }
    debug_assert!(
        out.len() < a.len() || !borrow,
        "magnitude subtraction underflowed"
    );
}

/// A low prefix multiplied by a nonzero factor can carry at most
/// `factor - 1`. Inspect the next lower word only when that carry
/// could decide whether the product needs a new high word.
#[inline]
pub(super) fn mul_digit_len(a: &[u64], factor: u64) -> usize {
    debug_assert!(factor != 0);
    let factor = u128::from(factor);
    let mut required = 1u128 << 64;
    for &word in a.iter().rev() {
        let product = u128::from(word) * factor;
        if product >= required {
            return a.len() + 1;
        }
        let gap = required - product;
        if gap >= factor {
            break;
        }
        required = gap << 64;
    }
    a.len()
}

/// The first row of a product overwrites every significant word.
#[inline]
pub(super) fn mul_digit(a: &[u64], factor: u64, out: &mut [u64]) {
    let mut carry = 0u64;
    for (slot, &word) in out[..a.len()].iter_mut().zip(a) {
        let product = u128::from(word) * u128::from(factor) + u128::from(carry);
        *slot = product as u64;
        carry = (product >> 64) as u64;
    }
    if let Some(top) = out.get_mut(a.len()) {
        *top = carry;
    } else {
        debug_assert_eq!(carry, 0);
    }
}

/// Multiply non-empty factors into a fresh zeroed tail.
pub(super) fn mul_zeroed(a: &[u64], b: &[u64], out: &mut [u64]) {
    debug_assert_eq!(out.len(), a.len() + b.len());
    debug_assert!(out.iter().all(|&word| word == 0));
    if a.len().min(b.len()) >= KARATSUBA_THRESHOLD {
        store_product(to_biguint(a) * to_biguint(b), out);
    } else if a.len() <= b.len() {
        schoolbook(a, b, out);
    } else {
        schoolbook(b, a, out);
    }
}

/// Both operands are the same, so large squares need just one conversion.
pub(super) fn square_zeroed(a: &[u64], out: &mut [u64]) {
    if a.len() < KARATSUBA_THRESHOLD {
        mul_zeroed(a, a, out);
    } else {
        let factor = to_biguint(a);
        store_product(&factor * &factor, out);
    }
}

/// Left-to-right binary exponentiation. Each buffer needs room for the
/// final power plus one word, as multiplying two normalized inputs can
/// leave at most one leading zero. The result borrows only the buffers.
pub(super) fn pow_bounded<'a>(
    base: &[u64],
    exponent: u32,
    [mut value, mut spare]: [&'a mut [u64]; 2],
) -> &'a [u64] {
    debug_assert!(exponent > 1 && !base.is_empty());
    let mut len = base.len();
    value[..len].copy_from_slice(base);
    for bit in (0..exponent.ilog2()).rev() {
        let square = &mut spare[..2 * len];
        if len == 1 {
            mul_digit(&value[..1], value[0], square);
        } else {
            square.fill(0);
            square_zeroed(&value[..len], square);
        }
        len = significant_len(square);
        if exponent & (1 << bit) == 0 {
            std::mem::swap(&mut value, &mut spare);
            continue;
        }
        let product = &mut value[..len + base.len()];
        if let [factor] = *base {
            mul_digit(&square[..len], factor, product);
        } else {
            product.fill(0);
            mul_zeroed(&square[..len], base, product);
        }
        len = significant_len(product);
    }
    &value[..len]
}

fn store_product(product: BigUint, out: &mut [u64]) {
    for (slot, digit) in out.iter_mut().zip(product.iter_u64_digits()) {
        *slot = digit;
    }
}

/// The first row overwrites the zeroed tail. Each later nonzero row
/// accumulates into the previous rows and appends its own high carry.
fn schoolbook(a: &[u64], b: &[u64], out: &mut [u64]) {
    if a[0] != 0 {
        mul_digit(b, a[0], &mut out[..=b.len()]);
    }
    for (i, &x) in a.iter().enumerate().skip(1) {
        if x == 0 {
            continue;
        }
        let row = &mut out[i..=i + b.len()];
        let mut carry = 0u64;
        for (slot, &y) in row.iter_mut().zip(b) {
            let t = u128::from(x) * u128::from(y) + u128::from(*slot) + u128::from(carry);
            *slot = t as u64;
            carry = (t >> 64) as u64;
        }
        row[b.len()] = carry;
    }
}

/// `(hi:lo) / d` and its remainder, for `hi < d` with `d`'s top bit set:
/// Hacker's Delight `divlu`, two native divisions.
#[inline]
fn div_wide(hi: u64, lo: u64, d: u64) -> (u64, u64) {
    debug_assert!(hi < d && d >> 63 == 1);
    const HALF: u64 = 1 << 32;
    let (d1, d0) = (d >> 32, d & (HALF - 1));
    let (l1, l0) = (lo >> 32, lo & (HALF - 1));
    let half_digit = |numerator: u64, next: u64| {
        let (mut q, mut r) = (numerator / d1, numerator % d1);
        while q >= HALF || q * d0 > ((r << 32) | next) {
            q -= 1;
            r += d1;
            if r >= HALF {
                break;
            }
        }
        q
    };
    let q1 = half_digit(hi, l1);
    let middle = ((hi << 32) | l1).wrapping_sub(q1.wrapping_mul(d));
    let q0 = half_digit(middle, l0);
    let remainder = ((middle << 32) | l0).wrapping_sub(q0.wrapping_mul(d));
    ((q1 << 32) | q0, remainder)
}

/// Write `a / d` and return `a % d` for non-empty `a` and nonzero `d`.
/// The quotient may omit the top word exactly when that word is zero.
pub(crate) fn div_digit(a: &[u64], d: u64, mut q: Option<&mut [u64]>) -> u64 {
    if d.is_power_of_two() {
        if let Some(q) = q {
            shr_truncated(a, d.trailing_zeros() as usize, q);
        }
        return a[0] & (d - 1);
    }
    let (&top, lower) = a.split_last().expect("non-empty dividend");
    if let Some(q) = q.as_deref_mut() {
        if let Some(slot) = q.get_mut(lower.len()) {
            *slot = top / d;
        } else {
            debug_assert!(top < d);
        }
    }
    let mut remainder = top % d;
    if u32::try_from(d).is_ok() {
        // Each remainder fits 32 bits, so each half-word step is an
        // exact native division without normalization or corrections.
        for (i, &word) in lower.iter().enumerate().rev() {
            let high = (remainder << 32) | (word >> 32);
            let low = ((high % d) << 32) | (word & u64::from(u32::MAX));
            if let Some(q) = q.as_deref_mut() {
                q[i] = ((high / d) << 32) | (low / d);
            }
            remainder = low % d;
        }
        return remainder;
    }
    // Keep the remainder scaled between steps. Its low `shift` bits
    // are zero, ready for the high bits of the next dividend word.
    let shift = d.leading_zeros();
    let d = d << shift;
    remainder <<= shift;
    for (i, &word) in lower.iter().enumerate().rev() {
        let spill = if shift == 0 { 0 } else { word >> (64 - shift) };
        let (digit, rest) = div_wide(remainder | spill, word << shift, d);
        if let Some(q) = q.as_deref_mut() {
            q[i] = digit;
        }
        remainder = rest;
    }
    remainder >> shift
}

/// Knuth, TAOCP vol. 2 §4.3.1, algorithm D over 64-bit digits.
/// For `a.len() >= b.len() >= 2`, write up to `a.len() - b.len() + 1`
/// quotient digits and/or `b.len()` remainder digits. A quotient span
/// can omit a leading zero when the high dividend prefix is below `b`.
pub(super) fn div_knuth(a: &[u64], b: &[u64], mut q: Option<&mut [u64]>, r: Option<&mut [u64]>) {
    let n = b.len();
    debug_assert!(n >= 2 && a.len() >= n);
    // D1: scale so the divisor's top digit has its high bit set.
    let shift = b[n - 1].leading_zeros();
    // Keep the same 16 stack words and spill at most once. An already
    // normalized divisor is borrowed directly for the entire division.
    let divisor_words = if shift == 0 { 0 } else { n };
    let mut work = SmallVec::<[u64; 16]>::from_elem(0, a.len() + 1 + divisor_words);
    let (u, scaled) = work.split_at_mut(a.len() + 1);
    shl_bits(a, shift, u);
    let v = if shift == 0 {
        b
    } else {
        shl_bits(b, shift, scaled);
        &*scaled
    };
    let (v_top, v_next) = (v[n - 1], v[n - 2]);
    let steps = q.as_ref().map_or(a.len() - n + 1, |out| out.len());
    debug_assert!(
        steps == a.len() - n + 1 || (steps == a.len() - n && compare(&a[steps..], b).is_lt())
    );
    for j in (0..steps).rev() {
        // D3: estimate the quotient digit from the top dividend digits.
        let (u_top, u_mid, u_low) = (u[j + n], u[j + n - 1], u[j + n - 2]);
        let (mut q_hat, mut r_hat) = if u_top == v_top {
            (u64::MAX, u_mid.checked_add(v_top))
        } else {
            let (q_hat, r_hat) = div_wide(u_top, u_mid, v_top);
            (q_hat, Some(r_hat))
        };
        while let Some(rest) = r_hat
            && u128::from(q_hat) * u128::from(v_next)
                > ((u128::from(rest) << 64) | u128::from(u_low))
        {
            q_hat -= 1;
            r_hat = rest.checked_add(v_top);
        }
        // D4: multiply and subtract.
        let window = &mut u[j..=j + n];
        let (mut carry, mut borrow) = (0u64, false);
        for (slot, &digit) in window.iter_mut().zip(v) {
            let product = u128::from(q_hat) * u128::from(digit) + u128::from(carry);
            carry = (product >> 64) as u64;
            (*slot, borrow) = slot.borrowing_sub(product as u64, borrow);
        }
        let (top, under) = window[n].borrowing_sub(carry, borrow);
        window[n] = top;
        // D6: add back when the estimate was one too large.
        if under {
            q_hat -= 1;
            let mut carry = false;
            for (slot, &digit) in window.iter_mut().zip(v) {
                (*slot, carry) = slot.carrying_add(digit, carry);
            }
            window[n] = window[n].wrapping_add(u64::from(carry));
        }
        if let Some(q) = q.as_deref_mut() {
            q[j] = q_hat;
        }
    }
    // D8: unscale the remainder.
    if let Some(r) = r {
        for (i, slot) in r[..n].iter_mut().enumerate() {
            *slot = if shift == 0 {
                u[i]
            } else {
                (u[i] >> shift) | (u[i + 1] << (64 - shift))
            };
        }
    }
}

/// `out[..=a.len()]` (or `out[..a.len()]` when `out` is that short) =
/// `a << shift` for `shift < 64`.
fn shl_bits(a: &[u64], shift: u32, out: &mut [u64]) {
    if shift == 0 {
        out[..a.len()].copy_from_slice(a);
        if let Some(top) = out.get_mut(a.len()) {
            *top = 0;
        }
        return;
    }
    let mut carry = 0u64;
    for (i, &x) in a.iter().enumerate() {
        out[i] = (x << shift) | carry;
        carry = x >> (64 - shift);
    }
    if let Some(top) = out.get_mut(a.len()) {
        *top = carry;
    } else {
        debug_assert_eq!(carry, 0, "missing output word for the high carry");
    }
}

/// Shift into a fresh GC tail. The skipped low words are already zero.
pub(super) fn shl_zeroed(a: &[u64], shift: usize, out: &mut [u64]) {
    shl_bits(a, (shift % 64) as u32, &mut out[shift / 64..]);
}

/// Only a negative arithmetic shift needs the discarded bits. Check the
/// partial word first to avoid scanning a long low prefix when possible.
#[inline]
pub(super) fn shift_loses_bits(a: &[u64], shift: usize) -> bool {
    let words = shift / 64;
    let bits = shift % 64;
    (bits != 0 && a[words] << (64 - bits) != 0) || a[..words].iter().any(|&word| word != 0)
}

/// Shift the magnitude toward zero. A partial-word shift can discard the
/// top word entirely, in which case the caller need not reserve space for it.
#[inline]
pub(super) fn shr_truncated(a: &[u64], shift: usize, out: &mut [u64]) {
    let bits = shift % 64;
    let source = &a[shift / 64..];
    if bits == 0 {
        out[..source.len()].copy_from_slice(source);
        return;
    }
    let last = source.len() - 1;
    for (dst, pair) in out[..last].iter_mut().zip(source.windows(2)) {
        *dst = (pair[0] >> bits) | (pair[1] << (64 - bits));
    }
    let high = source[last] >> bits;
    if let Some(dst) = out.get_mut(last) {
        *dst = high;
    } else {
        debug_assert_eq!(high, 0);
    }
}

/// `out[..min(a.len(), b.len())] = a & b`.
pub(crate) fn and(a: &[u64], b: &[u64], out: &mut [u64]) {
    for ((slot, &x), &y) in out.iter_mut().zip(a).zip(b) {
        *slot = x & y;
    }
}

/// `out[..max(a.len(), b.len())] = a | b`.
pub(crate) fn or(a: &[u64], b: &[u64], out: &mut [u64]) {
    merge(a, b, out, |x, y| x | y);
}

/// `out[..max(a.len(), b.len())] = a ^ b`.
pub(crate) fn xor(a: &[u64], b: &[u64], out: &mut [u64]) {
    merge(a, b, out, |x, y| x ^ y);
}

/// A digit-wise operation that keeps the longer operand's excess digits.
#[inline]
fn merge(a: &[u64], b: &[u64], out: &mut [u64], op: impl Fn(u64, u64) -> u64) {
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    for ((slot, &x), &y) in out.iter_mut().zip(long).zip(short) {
        *slot = op(x, y);
    }
    out[short.len()..long.len()].copy_from_slice(&long[short.len()..]);
}

/// The exact magnitude of a finite integral double. A 53-bit significand
/// can straddle two words, with only zero words below it.
pub(super) struct IntegralMagnitude {
    words: [u64; 2],
    offset: usize,
}

impl IntegralMagnitude {
    #[inline]
    pub(super) fn new(value: f64) -> Self {
        debug_assert!(value.is_finite() && value.fract() == 0.0);
        let value = value.abs();
        if value < (1u128 << 64) as f64 {
            return Self {
                words: [value as u64, 0],
                offset: 0,
            };
        }
        let bits = value.to_bits();
        let significand = (bits & ((1 << 52) - 1)) | (1 << 52);
        let shift = (bits >> 52) as usize - (1023 + 52);
        let pair = u128::from(significand) << (shift % 64);
        Self {
            words: [pair as u64, (pair >> 64) as u64],
            offset: shift / 64,
        }
    }

    #[inline]
    fn top(&self) -> &[u64] {
        match self.words {
            [0, 0] => &[],
            [_, 0] => &self.words[..1],
            _ => &self.words,
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.offset + self.top().len()
    }

    /// The allocator has already cleared all the low words.
    #[inline]
    pub(super) fn write_zeroed(&self, out: &mut [u64]) {
        debug_assert!(out[..self.offset].iter().all(|&word| word == 0));
        out[self.offset..].copy_from_slice(self.top());
    }

    /// Compare the normalized BigInt magnitude on the left with this
    /// double. Only an exact match of the high words needs the low bits.
    #[inline]
    pub(super) fn compare_lhs(&self, lhs: &[u64]) -> Ordering {
        let Some((low, top)) = lhs.split_at_checked(self.offset) else {
            return Ordering::Less;
        };
        compare(top, self.top()).then_with(|| {
            if low.iter().any(|&word| word != 0) {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
    }
}

/// A `num_bigint` magnitude over the same digits.
#[must_use]
pub(crate) fn to_biguint(digits: &[u64]) -> BigUint {
    let halves: SmallVec<[u32; 16]> = digits
        .iter()
        .flat_map(|&digit| [digit as u32, (digit >> 32) as u32])
        .collect();
    BigUint::from_slice(&halves)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn big(digits: &[u64]) -> BigUint {
        to_biguint(digits)
    }

    fn digits_of(value: &BigUint) -> Vec<u64> {
        value.to_u64_digits()
    }

    #[test]
    fn knuth_division_matches_reference() {
        for len in [5, 18] {
            let mut a = vec![u64::MAX; len];
            a[..5].copy_from_slice(&[u64::MAX, 7, u64::MAX - 3, 1 << 63, 42]);
            for top in [9, 1 << 63] {
                let b = [3, u64::MAX >> 1, top];
                let mut q = vec![0u64; len - b.len() + 1];
                let mut r = [0u64; 3];
                div_knuth(&a, &b, Some(&mut q), Some(&mut r));
                let (eq, er) = (big(&a) / big(&b), big(&a) % big(&b));
                assert_eq!(q[..significant_len(&q)], digits_of(&eq)[..]);
                assert_eq!(r[..significant_len(&r)], digits_of(&er)[..]);
            }
        }
    }

    #[test]
    fn one_digit_division_matches_reference() {
        let a = [u64::MAX, 0x0123_4567_89ab_cdef, 1 << 63, 5];
        for d in [1, 3, 10, 1 << 40, 1 << 63, u64::MAX, (1 << 63) + 1] {
            let mut q = [0u64; 4];
            let r = div_digit(&a, d, Some(&mut q));
            assert_eq!(div_digit(&a, d, None), r);
            let divisor = BigUint::from(d);
            assert_eq!(
                q[..significant_len(&q)],
                digits_of(&(big(&a) / &divisor))[..],
                "{d}"
            );
            assert_eq!(BigUint::from(r), big(&a) % &divisor, "{d}");
        }
    }

    #[test]
    fn schoolbook_and_large_multiplication_match_reference() {
        for low in [0, u64::MAX] {
            let a = [low, 0, u64::MAX, 0, 1];
            let b = [u64::MAX; 6];
            let mut out = [0; 11];
            mul_zeroed(&a, &b, &mut out);
            assert_eq!(big(&out), big(&a) * big(&b));
        }
        for len in [1, 5, KARATSUBA_THRESHOLD + 3] {
            let a: Vec<u64> = (0..len as u64)
                .map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
                .collect();
            let b: Vec<u64> = (0..len as u64).map(|i| !i).collect();
            let mut out = vec![0u64; a.len() + b.len()];
            mul_zeroed(&a, &b, &mut out);
            let n = significant_len(&out);
            assert_eq!(out[..n], digits_of(&(big(&a) * big(&b)))[..]);
        }
    }

    #[test]
    fn shifts_round_trip_and_report_lost_bits() {
        let a = [0x8000_0000_0000_0001u64, 3];
        let mut wide = [0u64; 4];
        shl_zeroed(&a, 67, &mut wide);
        let mut back = [0u64; 3];
        assert!(!shift_loses_bits(&wide, 67));
        shr_truncated(&wide, 67, &mut back);
        assert_eq!(back[..2], a);
        assert!(shift_loses_bits(&a, 1));
        let mut narrow = [0u64; 1];
        shr_truncated(&a, 2, &mut narrow);
        assert_eq!(narrow, [0xe000_0000_0000_0000]);
    }

    #[test]
    fn integral_doubles_convert_exactly() {
        use num_traits::FromPrimitive;
        for n in [0.0, -0.0, 1.0, -1.0, f64::MAX, f64::MIN]
            .into_iter()
            .chain((52..=1023).flat_map(|power| {
                let base = 2f64.powi(power);
                [base, base.next_up(), -base.next_up()]
            }))
        {
            let magnitude = IntegralMagnitude::new(n);
            let mut words = [0; 16];
            let digits = &mut words[..magnitude.len()];
            magnitude.write_zeroed(digits);
            let expected = BigUint::from_f64(n.abs()).unwrap();
            assert_eq!(digits, expected.to_u64_digits().as_slice(), "{n}");
            assert_eq!(magnitude.compare_lhs(digits), Ordering::Equal);
        }
    }
}
