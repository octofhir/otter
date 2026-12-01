//! Search completion from a proven, complete literal.
//!
//! # Contents
//! - Direct range publication from the existing width-preserving scan.
//! - First-match scans admit candidates before acquiring matcher buffers.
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
