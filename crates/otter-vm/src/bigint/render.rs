//! BigInt formatting from normalized, little-endian GC words.
//!
//! # Contents
//! - [`radix`] selects the conversion for a validated radix in 2..=36.
//! - [`render_aligned`] and [`render_packed`] extract power-of-two digits.
//! - [`decimal`] converts bounded inputs to groups of 19 decimal digits.
//!
//! # Invariants
//! - Only [`radix`] accepts a zero-length magnitude. A nonzero magnitude
//!   ends in a nonzero word. The result has no numeric suffix.
//! - Conversion borrows the GC words until the owned string is complete.
//!
//! # See also
//! - [`super::BigIntValue::to_string_radix`] owns the heap borrow.

#![forbid(unsafe_code)]

use super::{DECIMAL_BASE, INLINE_WORDS, digits};

pub(super) fn radix(negative: bool, magnitude: &[u64], radix: u32) -> String {
    if magnitude.is_empty() {
        return "0".to_owned();
    }
    match radix {
        2 => render_aligned::<8>(negative, magnitude),
        4 => render_aligned::<4>(negative, magnitude),
        8 => render_packed::<3>(negative, magnitude),
        16 => render_aligned::<2>(negative, magnitude),
        32 => render_packed::<5>(negative, magnitude),
        10 if magnitude.len() <= INLINE_WORDS => decimal(negative, magnitude),
        _ if magnitude.len() == 1 => render_digit(negative, magnitude[0], radix),
        _ => {
            let mut text = digits::to_biguint(magnitude).to_str_radix(radix);
            if negative {
                text.insert(0, '-');
            }
            text
        }
    }
}

/// Octal and base 32 split some digits across a word boundary. The high
/// fragment of the leading digit can extend past the last word.
fn render_packed<const BITS: usize>(negative: bool, magnitude: &[u64]) -> String {
    let top = magnitude[magnitude.len() - 1];
    let bits = magnitude.len() * 64 - top.leading_zeros() as usize;
    let count = bits.div_ceil(BITS);
    let mut text = Vec::with_capacity(count + usize::from(negative));
    if negative {
        text.push(b'-');
    }
    for i in (0..count).rev() {
        let offset = i * BITS;
        let index = offset / 64;
        let shift = offset % 64;
        let mut digit = magnitude[index] >> shift;
        if shift + BITS > 64 {
            digit |= magnitude.get(index + 1).copied().unwrap_or(0) << (64 - shift);
        }
        text.push(ALPHABET[digit as usize & ((1 << BITS) - 1)]);
    }
    String::from_utf8(text).expect("ASCII digits")
}

/// Keep quadratic regrouping bounded. Each base-10^19 word holds over 63
/// bits, so one extra word suffices for at most 17 binary limbs.
fn decimal(negative: bool, magnitude: &[u64]) -> String {
    match *magnitude {
        [low] if !negative => return low.to_string(),
        [low] => return (-i128::from(low)).to_string(),
        [low, high] => {
            let n = (u128::from(high) << 64) | u128::from(low);
            if !negative {
                return n.to_string();
            }
            return decimal_text(true, itoa::Buffer::new().format(n), &[]);
        }
        _ => {}
    }
    const _: () = assert!(INLINE_WORDS <= 63);
    let mut groups = [0u64; INLINE_WORDS + 1];
    let mut len = 0;
    for &word in magnitude.iter().rev() {
        // Multiply the decimal accumulator by 2^64, then add this word.
        // Since each group is below the base, the quotient fits a u64.
        let mut carry = u128::from(word);
        for group in &mut groups[..len] {
            let value = (u128::from(*group) << 64) | carry;
            *group = (value % DECIMAL_BASE) as u64;
            carry = value / DECIMAL_BASE;
        }
        if carry >= DECIMAL_BASE {
            groups[len] = (carry - DECIMAL_BASE) as u64;
            groups[len + 1] = 1;
            len += 2;
        } else if carry != 0 {
            groups[len] = carry as u64;
            len += 1;
        }
    }
    let (&first, rest) = groups[..len].split_last().expect("nonzero magnitude");
    decimal_text(negative, itoa::Buffer::new().format(first), rest)
}

fn decimal_text(negative: bool, first: &str, rest: &[u64]) -> String {
    const ZEROS: &str = "0000000000000000000";
    let mut text = String::with_capacity(usize::from(negative) + first.len() + 19 * rest.len());
    if negative {
        text.push('-');
    }
    text.push_str(first);
    let mut buffer = itoa::Buffer::new();
    for &group in rest.iter().rev() {
        let digits = buffer.format(group);
        text.push_str(&ZEROS[digits.len()..]);
        text.push_str(digits);
    }
    text
}

const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

/// Fixed-width ASCII expansion of each byte, most significant digit first.
/// Binary, quaternary and hex share this layout using 8, 4 and 2 digits.
const fn byte_digits<const WIDTH: usize>() -> [[u8; WIDTH]; 256] {
    let bits = 8 / WIDTH;
    let mask = (1 << bits) - 1;
    let mut table = [[0; WIDTH]; 256];
    let mut byte = 0;
    while byte < table.len() {
        let mut digit = 0;
        while digit < WIDTH {
            table[byte][WIDTH - 1 - digit] = ALPHABET[(byte >> (digit * bits)) & mask];
            digit += 1;
        }
        byte += 1;
    }
    table
}

/// Convert whole limbs to ASCII and trim only the most significant limb.
/// Each lower limb contributes all eight bytes, including leading zeros.
fn render_aligned<const WIDTH: usize>(negative: bool, magnitude: &[u64]) -> String {
    let table = &const { byte_digits::<WIDTH>() };
    let encode = |word: u64| {
        let bytes = word.to_be_bytes();
        let mut encoded = [[0; WIDTH]; 8];
        let mut i = 0;
        while i < bytes.len() {
            encoded[i] = table[usize::from(bytes[i])];
            i += 1;
        }
        encoded
    };
    let (&top, rest) = magnitude.split_last().expect("nonzero magnitude");
    let skip = top.leading_zeros() as usize / (8 / WIDTH);
    let digits = magnitude.len() * 8 * WIDTH - skip;
    let mut text = Vec::with_capacity(usize::from(negative) + digits);
    if negative {
        text.push(b'-');
    }
    text.extend_from_slice(&encode(top).as_flattened()[skip..]);
    for &word in rest.iter().rev() {
        text.extend_from_slice(encode(word).as_flattened());
    }
    String::from_utf8(text).expect("ASCII digits")
}

/// One digit rendered in `radix`, including its sign in the same allocation.
fn render_digit(negative: bool, mut digit: u64, radix: u32) -> String {
    let mut buffer = [0u8; 65];
    let mut at = buffer.len();
    while digit != 0 {
        at -= 1;
        buffer[at] = ALPHABET[(digit % u64::from(radix)) as usize];
        digit /= u64::from(radix);
    }
    if negative {
        at -= 1;
        buffer[at] = b'-';
    }
    std::str::from_utf8(&buffer[at..])
        .expect("ASCII digits")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigUint;

    #[test]
    fn formatted_groups_cross_word_and_decimal_boundaries() {
        let one = BigUint::from(1u8);
        for bits in [
            63usize, 64, 65, 126, 127, 128, 129, 191, 192, 193, 1024, 1088, 4096,
        ] {
            let power = &one << bits;
            for number in [&power - &one, power.clone(), &power + 0xfeed_u32] {
                let words = number.to_u64_digits();
                for base in [8, 10, 32] {
                    let expected = number.to_str_radix(base);
                    assert_eq!(radix(false, &words, base), expected);
                    assert_eq!(radix(true, &words, base), format!("-{expected}"));
                }
            }
        }
        for exponent in 1..=INLINE_WORDS as u32 {
            let power = BigUint::from(DECIMAL_BASE).pow(exponent);
            for number in [&power - &one, power.clone(), &power + &one] {
                let text = radix(true, &number.to_u64_digits(), 10);
                assert_eq!(text, format!("-{number}"));
            }
        }
    }
}
