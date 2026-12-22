//! Whole-subject matching for an ordered alternation of byte literals.
//!
//! # Contents
//! - [`AnchoredLiterals`] indexes exact alternatives by their entire spelling.
//!
//! # Invariants
//! - Only a capture-free split chain between absolute anchors qualifies.
//! - Each failed branch costs one explored frame. A duplicate retains its
//!   first ordinal, so both successful and exhausted searches charge exactly
//!   the same steps as backtracking.
//! - Length and boundary bytes select a contiguous, sorted bucket. A lookup
//!   compares full spellings only inside that bucket. The original first-unit
//!   filter decides whether a rejected start consumes any steps.
//!
//! # See also
//! - [`super::Regex::search_first`] publishes the overall match range.

use crate::program::{Insn, Program};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(super) struct AnchoredLiterals {
    words: Box<[Word]>,
    offsets: Box<[usize]>,
    starts: [u64; 4],
    empty_start: bool,
    branches: usize,
    max_len: usize,
}

#[derive(Debug, Clone)]
struct Word {
    bytes: Box<[u8]>,
    ordinal: usize,
}

/// Mix the boundaries independently of the middle. Collisions share a
/// sorted bucket, keeping lookup logarithmic even for common affixes.
#[inline]
fn bucket(bytes: &[u8], mask: usize) -> usize {
    let first = bytes.first().copied().unwrap_or_default();
    let last = bytes.last().copied().unwrap_or_default();
    (bytes.len().wrapping_mul(31) ^ (usize::from(first) * 17) ^ usize::from(last)) & mask
}

impl AnchoredLiterals {
    pub(super) fn from_program(program: &Program) -> Option<Arc<Self>> {
        use Insn::{AssertEnd, AssertStart, Jump, Match, Split};

        let [
            AssertStart { multiline: false },
            body @ ..,
            last,
            AssertEnd { multiline: false },
            Match,
        ] = program.insns.as_slice()
        else {
            return None;
        };
        if program.group_count != 0 || body.is_empty() {
            return None;
        }
        let (branches, remainder) = body.as_chunks::<3>();
        if !remainder.is_empty() {
            return None;
        }
        let end_anchor = program.insns.len() - 2;
        let count = branches.len() + 1;
        let mut words = Vec::with_capacity(count);
        for (i, branch) in branches.iter().enumerate() {
            let [Split(first, next), literal, Jump(end)] = branch else {
                return None;
            };
            let pc = 1 + i * 3;
            if (*first, *next, *end) != (pc + 1, pc + 3, end_anchor) {
                return None;
            }
            words.push(Word {
                bytes: literal_bytes(literal)?,
                ordinal: i + 1,
            });
        }
        words.push(Word {
            bytes: literal_bytes(last)?,
            ordinal: count,
        });
        let max_len = words.iter().map(|word| word.bytes.len()).max()?;
        let buckets = count.checked_next_power_of_two()?;
        let mask = buckets - 1;
        let order = |a: &Word, b: &Word| {
            bucket(&a.bytes, mask)
                .cmp(&bucket(&b.bytes, mask))
                .then_with(|| a.bytes.cmp(&b.bytes))
                .then_with(|| a.ordinal.cmp(&b.ordinal))
        };
        words.sort_unstable_by(order);
        words.dedup_by(|a, b| a.bytes == b.bytes);
        let mut offsets = vec![0; buckets + 1];
        for word in &words {
            offsets[bucket(&word.bytes, mask) + 1] += 1;
        }
        for idx in 1..offsets.len() {
            offsets[idx] += offsets[idx - 1];
        }
        let mut starts = [u64::MAX; 4];
        if let Some(filter) = &program.prefilter {
            starts = [0; 4];
            for byte in 0..=255 {
                if filter.cp_may_start(byte) {
                    starts[byte as usize / 64] |= 1 << (byte % 64);
                }
            }
        }
        Some(Arc::new(Self {
            words: words.into_boxed_slice(),
            offsets: offsets.into_boxed_slice(),
            starts,
            empty_start: program.prefilter.is_none(),
            branches: count,
            max_len,
        }))
    }

    #[inline]
    pub(super) fn lookup(&self, subject: &[u8]) -> (bool, u64) {
        let may_start = subject.first().map_or(self.empty_start, |&b| {
            self.starts[usize::from(b) / 64] & (1 << (b % 64)) != 0
        });
        if !may_start {
            return (false, 0);
        }
        if subject.len() <= self.max_len {
            let i = bucket(subject, self.offsets.len() - 2);
            let candidates = &self.words[self.offsets[i]..self.offsets[i + 1]];
            if let Ok(index) = candidates.binary_search_by(|word| word.bytes.as_ref().cmp(subject))
            {
                return (true, candidates[index].ordinal as u64);
            }
        }
        (false, self.branches as u64)
    }
}

fn literal_bytes(insn: &Insn) -> Option<Box<[u8]>> {
    match insn {
        Insn::Char {
            cp,
            ignore_case: false,
        } => Some(Box::new([u8::try_from(*cp).ok()?])),
        Insn::CharSeq(units) => units.iter().map(|&unit| u8::try_from(unit).ok()).collect(),
        _ => None,
    }
}
