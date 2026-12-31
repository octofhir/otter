//! Wordwise operations on the hole bits of a dense numeric array.
//!
//! # Contents
//! - [any] and [last_present] inspect ranges without decoding element words.
//! - [append_holes] marks a newly published gap without touching its payload.
//! - [present] skips whole blocks of absent elements.
//! - [copy_within] moves a possibly overlapping interval and updates its population.
//! - [splice] rebuilds a shifted bitmap without reading destination memory.
//! - [overwrite] replaces an interval and reports how many holes it held.
//!
//! # Invariants
//! A set bit denotes a hole. Bit zero is the lowest element of a word.
//! All bitmap words are initialized, including the zeroed reserve. The
//! caller checks logical lengths before lending the affected bits.
//!
//! # See also
//! [super::ElementSlabBody] owns the length, representation and hole count.

#![forbid(unsafe_code)]

/// All bits from the previous length onward are clear. Preserve the
/// preceding partial block and leave every bit beyond the new end clear.
pub(super) fn append_holes(bits: &mut [u64], start: usize, end: usize) {
    debug_assert!(start < end);
    let first = start / 64;
    let last = (end - 1) / 64;
    let head = u64::MAX << (start % 64);
    let tail = u64::MAX >> (63 - (end - 1) % 64);
    if first == last {
        bits[first] |= head & tail;
    } else {
        bits[first] |= head;
        bits[first + 1..last].fill(u64::MAX);
        bits[last] = tail;
    }
}

/// Yield only clear bits, stopping at the logical end of a partial block.
pub(super) fn present(bits: &[u64], len: usize) -> impl Iterator<Item = u32> + '_ {
    bits.iter().enumerate().flat_map(move |(block, &holes)| {
        let base = block * 64;
        let mut live = !holes & (u64::MAX >> (64 - (len - base).min(64)));
        std::iter::from_fn(move || {
            if live == 0 {
                return None;
            }
            let index = base as u32 + live.trailing_zeros();
            live &= live - 1;
            Some(index)
        })
    })
}

/// Test only the requested bits, including partial first and last words.
#[inline]
pub(super) fn any(bits: &[u64], start: usize, end: usize) -> bool {
    if start >= end {
        return false;
    }
    if end - start == 1 {
        return bits[start / 64] & (1_u64 << (start % 64)) != 0;
    }
    let first = start / 64;
    let last = (end - 1) / 64;
    let head = u64::MAX << (start % 64);
    let tail = u64::MAX >> (63 - (end - 1) % 64);
    if first == last {
        return bits[first] & head & tail != 0;
    }
    bits[first] & head != 0
        || bits[last] & tail != 0
        || bits[first + 1..last].iter().any(|&word| word != 0)
}

/// Find the highest clear bit. Bits beyond the live end also read as
/// clear, so mask that boundary before scanning full blocks backwards.
pub(super) fn last_present(bits: &[u64], start: usize, end: usize) -> Option<usize> {
    let last = end.checked_sub(1)?;
    let mut mask = u64::MAX >> (63 - last % 64);
    for block in (start / 64..=last / 64).rev() {
        let present = !bits[block] & mask;
        if present != 0 {
            let index = block * 64 + (63 - present.leading_zeros() as usize);
            return (index >= start).then_some(index);
        }
        mask = u64::MAX;
    }
    None
}

/// Read up to one word starting at an arbitrary bit. Only read the next
/// word if the requested bits cross a boundary, even for a short last word.
#[inline]
fn window(bits: &[u64], start: usize, width: usize) -> u64 {
    let word = start / 64;
    let shift = start % 64;
    let mut value = bits[word] >> shift;
    if shift + width > 64 {
        value |= bits[word + 1] << (64 - shift);
    }
    value
}

/// Assemble each destination word once in final order. Retained slots come
/// from the old bitmap, which is empty for a packed source. Only inserted
/// slots invoke the callback, in increasing order and exactly once each.
pub(super) fn splice(
    source: &[u64],
    removed: std::ops::Range<usize>,
    inserted: usize,
    len: usize,
    mut insert_hole: impl FnMut(usize) -> bool,
) -> impl ExactSizeIterator<Item = u64> {
    let tail = removed.start + inserted;
    (0..len.div_ceil(64)).map(move |block| {
        let base = block * 64;
        let end = (base + 64).min(len);
        let mut holes = 0;
        if !source.is_empty() {
            if base < removed.start {
                let width = end.min(removed.start) - base;
                holes = source[block] & (u64::MAX >> (64 - width));
            }
            if end > tail {
                let first = base.max(tail);
                let width = end - first;
                let from = removed.end + (first - tail);
                let word = window(source, from, width) & (u64::MAX >> (64 - width));
                holes |= word << (first - base);
            }
        }
        for index in base.max(removed.start)..end.min(tail) {
            holes |= u64::from(insert_hole(index - removed.start)) << (index - base);
        }
        holes
    })
}

/// Match slice copy_within semantics. Visit destination words in memmove
/// order, reading the entire source window before changing its destination.
/// Each destination word contributes exactly once to the updated count.
pub(super) fn copy_within(
    bits: &mut [u64],
    mut total: u32,
    from: usize,
    to: usize,
    count: usize,
) -> u32 {
    if count == 0 || from == to {
        return total;
    }
    let end = to + count;
    let first = to / 64;
    let last = (end - 1) / 64;
    for step in 0..=last - first {
        let word = if to < from { first + step } else { last - step };
        let base = word * 64;
        let start = to.max(base);
        let width = end.min(base + 64) - start;
        let shift = start - base;
        let incoming = window(bits, from + (start - to), width);
        let mask = (u64::MAX >> (64 - width)) << shift;
        let old = bits[word];
        let new = (old & !mask) | ((incoming << shift) & mask);
        total = total - old.count_ones() + new.count_ones();
        bits[word] = new;
    }
    total
}

/// Replace only the requested bits. Return the old population so the caller
/// can update the exact count without rescanning the remainder of the slab.
pub(super) fn overwrite(bits: &mut [u64], start: usize, end: usize, holes: bool) -> u32 {
    debug_assert!(start < end);
    let fill = if holes { u64::MAX } else { 0 };
    let replace = |word: &mut u64, mask: u64| {
        let old = *word & mask;
        *word = (*word & !mask) | (fill & mask);
        old.count_ones()
    };
    let blocks = &mut bits[start / 64..end.div_ceil(64)];
    let head = u64::MAX << (start % 64);
    let tail = u64::MAX >> (63 - (end - 1) % 64);
    if blocks.len() == 1 {
        return replace(&mut blocks[0], head & tail);
    }
    let (first, rest) = blocks.split_first_mut().unwrap();
    let (last, middle) = rest.split_last_mut().unwrap();
    let mut removed = replace(first, head) + replace(last, tail);
    for word in middle {
        removed += word.count_ones();
        *word = fill;
    }
    removed
}

#[cfg(test)]
mod tests {
    #[test]
    fn rebuilt_splice_masks_match_vec_across_unaligned_ranges() {
        let source: Vec<_> = (0..197).map(|i| (i * 19 + i / 7) % 11 < 5).collect();
        let pack = |values: &[bool]| {
            values
                .chunks(64)
                .map(|block| {
                    block
                        .iter()
                        .enumerate()
                        .fold(0_u64, |word, (i, &hole)| word | (u64::from(hole) << i))
                })
                .collect::<Vec<_>>()
        };
        let bits = pack(&source);
        for start in [0, 1, 62, 63, 64, 65, 128, 195, 197] {
            let remaining = source.len() - start;
            for delete in [0, 1, 2, 63, 64, 65, remaining] {
                if delete > remaining {
                    continue;
                }
                for insert in [0, 1, 2, 62, 63, 64, 65, 133] {
                    let item = |i: usize| i % 3 == 1;
                    let range = start..start + delete;
                    let mut expected = source.clone();
                    expected.splice(range.clone(), (0..insert).map(item));
                    let mut calls = 0;
                    let actual = super::splice(&bits, range, insert, expected.len(), |i| {
                        assert_eq!(i, calls);
                        calls += 1;
                        item(i)
                    })
                    .collect::<Vec<_>>();
                    assert_eq!(actual, pack(&expected), "{start} {delete} {insert}");
                    assert_eq!(calls, insert);
                }
            }
        }
    }

    #[test]
    fn gaps_preserve_the_prefix_and_exclude_reserved_slots() {
        for start in [0, 1, 63, 64, 65, 127, 128, 191] {
            for end in start + 1..=192 {
                let mut bits = [0; 3];
                if start > 0 {
                    bits[0] = 1;
                }
                super::append_holes(&mut bits, start, end);
                assert!(super::present(&bits[..end.div_ceil(64)], end).eq(1..start as u32));
                assert!(!super::any(&bits, end, 192));
            }
        }
    }

    #[test]
    fn highest_present_ignores_holes_and_outside_bits() {
        let mut holes = [u64::MAX; 4];
        for i in [0usize, 63, 64, 196, 255] {
            holes[i / 64] &= !(1_u64 << (i % 64));
        }
        for start in [0, 1, 63, 64, 65, 128, 196, 197, 255, 256] {
            for end in start..=256 {
                let expected = (start..end)
                    .rev()
                    .find(|&i| holes[i / 64] & (1_u64 << (i % 64)) == 0);
                assert_eq!(super::last_present(&holes, start, end), expected);
            }
        }
    }

    #[test]
    fn overlapping_and_disjoint_moves_match_slice_copy_within() {
        const N: usize = 320;
        let original: [bool; N] = std::array::from_fn(|i| (i * 31 + i / 7) % 19 < 8);
        let mut packed = [0_u64; N / 64];
        for (i, &hole) in original.iter().enumerate() {
            packed[i / 64] |= u64::from(hole) << (i % 64);
        }
        let holes = packed.iter().map(|x| x.count_ones()).sum();
        for from in [0_usize, 1, 17, 63, 64, 65, 127, 180, 255, 319] {
            for to in [0, 1, 31, 63, 64, 65, 129, 192, 255, 319] {
                let limit = N - from.max(to);
                for count in [0, 1, 2, 63, 64, 65, 127, 128, 129, limit] {
                    if count > limit {
                        continue;
                    }
                    let mut expected = original;
                    expected.copy_within(from..from + count, to);
                    let mut bits = packed;
                    let actual = super::copy_within(&mut bits, holes, from, to, count);
                    assert_eq!(actual as usize, expected.iter().filter(|&&h| h).count());
                    for (i, &hole) in expected.iter().enumerate() {
                        assert_eq!(
                            bits[i / 64] & (1_u64 << (i % 64)) != 0,
                            hole,
                            "from={from} to={to} count={count} i={i}"
                        );
                    }
                }
            }
        }
    }
}
