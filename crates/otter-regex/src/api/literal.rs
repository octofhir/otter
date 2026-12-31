//! Search completion from a proven, complete literal.
//!
//! # Contents
//! - Direct range publication from the existing width-preserving scan.
//! - First-match scans admit candidates before acquiring matcher buffers.
//! - Bulk literal scans visit disjoint ranges without matcher scratch.
//! - Exact candidate work accounting for leftmost and sticky searches.
//!
//! # Invariants
//! - Admission proves a nonempty, untruncated, capture-free code-unit literal.
//! - A leftmost occurrence proves both endpoints without another comparison.
//! - A sticky search considers only its position. A prefilter-positive attempt
//!   consumes one step even when the remaining literal fails, as in both tiers.
//! - No matcher stack, undo log or executable mapping is needed.
//!
//! # See also
//! - [`crate::program::RequiredLiteral::for_complete_program`] owns admission.
//! - `Regex::find_on_tier` bypasses completion for differential tests.

use super::*;

impl Regex {
    /// Visit all non-overlapping matches of a complete literal from offset
    /// zero. The last successful range and number of candidate attempts are
    /// returned without taking matcher scratch. Other patterns return `None`
    /// without visiting anything.
    pub fn visit_literal_matches<U: Unit>(
        &self,
        text: &[U],
        step_limit: u64,
        mut visit: impl FnMut(core::ops::Range<usize>),
    ) -> Option<(Result<Option<core::ops::Range<usize>>, ExecError>, u64)> {
        let literal = self.complete_literal()?;
        let mut last = None;
        let mut steps = 0u64;
        let mut record = |start, end| {
            steps += 1;
            if steps > step_limit {
                return false;
            }
            visit(start..end);
            last = Some(start..end);
            true
        };
        if let [unit] = literal.units() {
            let Some(unit) = U::narrow(*unit) else {
                return Some((Ok(None), 0));
            };
            let mut next = 0;
            while let Some(offset) = U::position(&text[next..], unit) {
                let start = next + offset;
                next = (start + 32).min(text.len());
                // Search over long gaps by vector and walk the short run
                // after each hit without reentering the finder per unit.
                for (offset, &candidate) in text[start..next].iter().enumerate() {
                    let at = start + offset;
                    if candidate == unit && !record(at, at + 1) {
                        return Some((Err(ExecError::StepLimitExceeded), steps));
                    }
                }
            }
        } else {
            let mut next = 0;
            while let Some(start) = literal.find(text, next) {
                next = start + literal.units().len();
                if !record(start, next) {
                    return Some((Err(ExecError::StepLimitExceeded), steps));
                }
            }
        }
        Some((Ok(last), steps))
    }

    pub(super) fn literal_range<U: Unit>(
        &self,
        literal: &RequiredLiteral,
        text: &[U],
        start: usize,
        anchored: bool,
        budget_exhausted: bool,
    ) -> (Result<Option<[u64; 2]>, ExecError>, u64) {
        let at = if anchored {
            if !self.may_start_at(text, start) {
                return (Ok(None), 0);
            }
            start
        } else {
            let Some(at) = literal.find(text, start) else {
                return (Ok(None), 0);
            };
            at
        };
        if budget_exhausted {
            return (Err(ExecError::StepLimitExceeded), 1);
        }
        let end = at + literal.units().len();
        if anchored && text.get(..end).and_then(|text| literal.find(text, at)) != Some(at) {
            return (Ok(None), 1);
        }
        (Ok(Some([at as u64, end as u64])), 1)
    }
}

impl<U: Unit> Matches<'_, '_, U> {
    pub(super) fn advance_literal(
        &mut self,
        literal: &RequiredLiteral,
    ) -> Option<Result<(), ExecError>> {
        let (found, steps) = self.regex.literal_range(
            literal,
            self.text,
            self.next_start,
            self.anchored,
            self.steps_executed.saturating_add(1) > self.config.step_limit,
        );
        self.steps_executed = self.steps_executed.saturating_add(steps);
        match found {
            Ok(Some(range)) => {
                self.scratch.literal = range;
                self.next_start = range[1] as usize;
                Some(Ok(()))
            }
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}
