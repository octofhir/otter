//! Compact edits for RegExp replacement with a constant string.
//!
//! # Contents
//! - Store each changed subject range once. The template span is shared.
//! - Join adjacent deletions and ignore empty deletions.
//! - Expose just the changed ranges for the string assembler.
//!
//! # Invariants
//! - Edits are ordered and disjoint, as yielded by the matcher.
//! - The plan contains no heap addresses and keeps no match scratch.
//!
//! # See also
//! - `super::template` owns expansion for substitution templates.

use std::ops::Range;

use smallvec::SmallVec;

pub(super) struct Edits {
    ranges: SmallVec<[Range<u32>; 24]>,
    replacement_len: u32,
    output_len: usize,
}

impl Edits {
    pub(super) fn new(subject_len: usize, replacement_len: usize) -> Self {
        Self {
            ranges: SmallVec::new(),
            replacement_len: replacement_len as u32,
            output_len: subject_len,
        }
    }

    pub(super) fn push(&mut self, range: Range<usize>) {
        if self.replacement_len == 0 && range.is_empty() {
            return;
        }
        self.output_len = self.output_len - range.len() + self.replacement_len as usize;
        let range = range.start as u32..range.end as u32;
        if self.replacement_len == 0
            && let Some(previous) = self.ranges.last_mut()
            && previous.end == range.start
        {
            previous.end = range.end;
        } else {
            self.ranges.push(range);
        }
    }

    pub(super) fn length(&self) -> usize {
        self.output_len
    }

    pub(super) fn is_unchanged(&self) -> bool {
        self.ranges.is_empty()
    }

    pub(super) fn ranges(&self) -> &[Range<u32>] {
        &self.ranges
    }
}
