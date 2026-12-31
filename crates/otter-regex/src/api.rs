//! The public API surface — [`Regex`], [`Match`], and lending match searches.
//!
//! This is the exact surface a host VM consumes. A
//! [`Regex`] is compiled once from a UTF-16 (or `&str`) pattern plus [`Flags`];
//! [`Regex::find_utf16`] runs it against a UTF-16 subject from a start offset,
//! yielding [`Match`]es. The stateful JS flags `g`/`d` are handled by the
//! host *above* this API; the host selects `y` per search with
//! [`Matches::anchored`].
//!
//! # Contents
//! - [`Regex`] — a compiled pattern.
//! - [`Match`] — overall range, capture ranges, named-group access.
//! - [`Matches`] — lending search with borrowed views and owned collection,
//!   leftmost or anchored at its position.
//! - [`crate::NamedGroups`] — deterministic, deduplicated named-group iterator.
//! - [`MatchScratch`] — matcher buffers a host reuses across searches.
//!
//! # Invariants
//! - Clones share the lowered program and literal index. Each clone starts
//!   with cold native counters and owns any machine code it later generates.
//! - All [`Match`] offsets are UTF-16 code-unit indices.
//! - [`Match::captures`] is 1-based (index 0 = group 1); group 0 is
//!   [`Match::range`].
//! - [`Match::named_groups`] yields source order, deduplicating duplicate names
//!   (ES2025) and preferring the alternative that matched.
//! - [`Match::named_group_index`] owns named-capture selection; equal capture
//!   ranges do not make distinct capture groups interchangeable.
//! - A successful scan always advances `next_start` past the current match, so
//!   the search terminates even on zero-width matches.
//! - An anchored search tries only its own position; its first failure ends
//!   it, so it never pays for a later candidate.
//! - Under Unicode semantics a start between the halves of a surrogate pair
//!   searches from the pair's lead.
//! - A regex searched often enough runs its searches as machine code
//!   ([`crate::exec::native`]) when the emitter covers its program; matches,
//!   capture ranges and step counts are exactly the interpreter's.
//! - A search owns its matcher buffers; a host that passes a
//!   [`MatchScratch`] in gets it back from [`Matches::into_scratch`], so
//!   sharing a [`Regex`] never serializes matching.
//! - A repeat scan belongs to one immutable subject and program. No scan
//!   results survive a new search. Kept captures retain their own extent.
//! - [`Matches::next_slots`] preserves the last success before another
//!   attempt can overwrite the current capture bank.
//! - A capture-free choice of whole byte literals can answer a one-byte search
//!   by spelling. Its first matching branch ordinal preserves the step budget.
//! - A complete literal scan writes its two result slots directly, without
//!   matcher buffers or native compilation. Sticky failures charge the same
//!   candidate attempt as the backtracker; unanchored scans charge only hits.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-regexp.prototype.exec> (§22.2.7.2)

use std::sync::Arc;

use crate::matches::{Match, MatchBatch, MatchRecord, Slots};

use crate::cursor::{Input, Unit};
use crate::error::{ExecError, RegexError};
use crate::exec::ExecConfig;
use crate::exec::backtrack;
use crate::exec::native::{self, NativeCode, NativeTier, Outcome, State, Window};
use crate::flags::Flags;
use crate::program::{Program, RequiredLiteral};

mod anchored_literals;
mod literal;

use anchored_literals::AnchoredLiterals;

#[cfg(test)]
mod literal_tests;

/// A compiled regular expression.
///
/// Cheap to share by reference; holds the lowered [`Program`] and the flags it
/// was compiled under. Construct with [`Regex::compile_utf16`] (the primary
/// path for UTF-16 hosts) or [`Regex::compile_str`].
#[derive(Debug, Clone)]
pub struct Regex {
    program: Arc<Program>,
    anchored_literals: Option<Arc<AnchoredLiterals>>,
    flags: Flags,
    native: NativeTier,
    /// Some capture group has a name.
    named: bool,
}

/// Matcher buffers a host keeps between searches.
///
/// A search takes them by value ([`Regex::find_utf16_with`],
/// [`Regex::find_latin1_with`]) and hands them back with
/// [`Matches::into_scratch`], so a hot `exec`/`test` loop reuses one backtrack
/// stack, undo log and capture array instead of allocating and growing fresh
/// ones per call. Buffers a search grew past a small bound come back empty.
///
/// The buffers live behind one box, so handing them between a host and a
/// search moves a pointer.
#[derive(Debug, Default)]
pub struct MatchScratch(Option<Box<Buffers>>);

impl MatchScratch {
    /// The group slots of the last match delivered by [`Regex::search_first`]
    /// or [`Matches::next_slots`], read in place: `[start, end)` per group,
    /// group zero first. Empty when that search found no match.
    #[inline]
    #[must_use]
    pub fn last_match(&self) -> MatchSlots<'_> {
        let Some(buffers) = self.0.as_ref() else {
            return MatchSlots(Slots::Encoded(&[]));
        };
        MatchSlots(match buffers.last {
            LastSlots::None => Slots::Encoded(&[]),
            LastSlots::Literal => Slots::Encoded(&buffers.literal),
            LastSlots::Native(count) => {
                Slots::Encoded(buffers.native.captures().get(..count).unwrap_or(&[]))
            }
            LastSlots::Interpreted(count) => {
                Slots::Interpreted(buffers.interpreter.captures().get(..count).unwrap_or(&[]))
            }
            LastSlots::Retained(count) => {
                Slots::Encoded(buffers.retained.get(..count).unwrap_or(&[]))
            }
        })
    }

    /// Hand back buffers a search grew past the retained bound, so a
    /// pathological subject does not pin them for the host.
    #[inline]
    pub fn release_oversized(&mut self) {
        if self
            .0
            .as_ref()
            .is_some_and(|buffers| buffers.is_oversized())
        {
            *self = Self::default();
        }
    }
}

/// Group slots of a match, read in place from the search's scratch: each
/// group's `[start, end)` as the matcher left them.
#[derive(Debug, Clone, Copy)]
pub struct MatchSlots<'a>(Slots<'a>);

impl MatchSlots<'_> {
    /// Groups, group zero included.
    #[inline]
    #[must_use]
    pub fn groups(self) -> usize {
        self.0.len() / 2
    }

    /// Group `index`, `None` when it did not participate.
    #[inline]
    #[must_use]
    pub fn group(self, index: usize) -> Option<core::ops::Range<usize>> {
        match self.0 {
            Slots::Encoded(slots) => {
                // A group the matcher closed without opening reads as absent
                // from its end.
                let end = *slots.get(2 * index + 1)?;
                (end != crate::exec::native::NONE).then(|| slots[2 * index] as usize..end as usize)
            }
            Slots::Interpreted(slots) => {
                let start = (*slots.get(2 * index)?)?;
                let end = (*slots.get(2 * index + 1)?)?;
                Some(start..end)
            }
        }
    }

    /// The whole match.
    #[inline]
    #[must_use]
    pub fn range(self) -> core::ops::Range<usize> {
        self.group(0).unwrap_or(0..0)
    }

    /// Sum the UTF-16 lengths in one pass, including the whole match and
    /// ignoring nonparticipating groups. None if the sum will not fit Int32.
    #[must_use]
    pub fn capture_length_i32(self) -> Option<i32> {
        let length = match self.0 {
            Slots::Encoded(slots) => {
                let mut total = 0u64;
                for &[start, end] in slots.as_chunks::<2>().0 {
                    if end != native::NONE {
                        total = total.saturating_add(end.saturating_sub(start));
                    }
                }
                total
            }
            Slots::Interpreted(slots) => {
                let mut total = 0u64;
                for &[start, end] in slots.as_chunks::<2>().0 {
                    if let (Some(start), Some(end)) = (start, end) {
                        total = total.saturating_add(end.saturating_sub(start) as u64);
                    }
                }
                total
            }
        };
        i32::try_from(length).ok()
    }

    /// Every group's offsets as `u32` pairs, [`crate::NO_OFFSET`] for both
    /// ends of a group that did not participate.
    #[inline]
    pub fn write_offsets(self, out: &mut Vec<u32>) {
        self.0.write_offsets(out);
    }
}

/// The buffers of both tiers.
#[derive(Debug, Default)]
struct Buffers {
    interpreter: backtrack::Scratch,
    native: native::Scratch,
    literal: [u64; 2],
    /// Which buffer holds the slots of the last match a kept search found.
    last: LastSlots,
    /// The last successful capture slots when the work buffer is tried again.
    retained: Vec<u64>,
    /// The native matcher's invariant inputs, prepared once on the first native
    /// window of a search and reused by every later window. Its raw pointers
    /// borrow the sibling `native` buffers (whose boxed home keeps its address
    /// for the whole search) plus the regex, code and subject the search
    /// borrows. A fresh search clears it before its first window.
    native_state: Option<State>,
}

impl Buffers {
    fn is_oversized(&self) -> bool {
        self.interpreter.is_oversized()
            || self.native.is_oversized()
            || self.retained.capacity() > 1024
    }

    fn retain_last(&mut self, program: &Program) {
        match self.last {
            LastSlots::Native(_) => self.native.retain_captures(
                &mut self.retained,
                self.native_state
                    .as_mut()
                    .expect("prepared successful match"),
                program.slot_count(),
            ),
            LastSlots::Interpreted(_) => {
                self.retained.clear();
                let slots = &self.interpreter.captures()[..program.capture_slot_count()];
                for pair in slots.as_chunks::<2>().0 {
                    self.retained.extend(match *pair {
                        [Some(start), Some(end)] => [start as u64, end as u64],
                        _ => [native::NONE; 2],
                    });
                }
            }
            _ => return,
        }
        self.last = LastSlots::Retained(program.capture_slot_count());
    }
}

/// The execution whose buffer holds the last kept match's slots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum LastSlots {
    #[default]
    None,
    Literal,
    Native(usize),
    Interpreted(usize),
    Retained(usize),
}

impl Regex {
    /// Compile a pattern given as UTF-16 code units. This is the primary entry
    /// point for UTF-16 hosts (e.g. a JS engine): JS-only escapes (`\u{...}`,
    /// surrogate pairs) are preserved exactly with no lossy text conversion.
    pub fn compile_utf16(pattern: &[u16], flags: Flags) -> Result<Self, RegexError> {
        let parsed = crate::parser::parse(pattern, flags)?;
        let program = crate::ir::lower(parsed, flags);
        let named = program.names.iter().any(|name| !name.is_empty());
        Ok(Self {
            anchored_literals: AnchoredLiterals::from_program(&program),
            program: Arc::new(program),
            flags,
            native: NativeTier::default(),
            named,
        })
    }

    /// Compile a pattern given as a `&str`. For syntax validation without a
    /// matcher, use [`crate::validate_utf16`].
    pub fn compile_str(pattern: &str, flags: Flags) -> Result<Self, RegexError> {
        let units: Vec<u16> = pattern.encode_utf16().collect();
        Self::compile_utf16(&units, flags)
    }

    /// The flags this regex was compiled under.
    #[must_use]
    pub fn flags(&self) -> Flags {
        self.flags
    }

    /// Number of capturing groups (group 0 excluded).
    #[must_use]
    pub fn group_count(&self) -> u32 {
        self.program.group_count
    }

    /// Whether some capture group has a name.
    #[must_use]
    pub fn has_named_groups(&self) -> bool {
        self.named
    }

    /// Capture-group names in source order, the empty string for an unnamed
    /// group; index `i` names group `i + 1`.
    #[must_use]
    pub fn group_names(&self) -> &Arc<[String]> {
        &self.program.names
    }

    /// Search `text` (UTF-16 code units) from code-unit offset `start`, yielding
    /// successive non-overlapping matches. Each item is `Ok(Match)` or, if the
    /// [`ExecConfig`] step budget is exhausted, exactly one
    /// [`ExecError::StepLimitExceeded`] after which the iterator ends.
    #[must_use]
    pub fn find_utf16<'r, 't>(
        &'r self,
        text: &'t [u16],
        start: usize,
        config: ExecConfig,
    ) -> Matches<'r, 't> {
        self.find_units(text, start, config, MatchScratch::default())
    }

    /// Search a one-byte subject — every code unit below `0x100`, one byte
    /// each — exactly as [`Regex::find_utf16`] searches its UTF-16 form, with
    /// the same code-unit offsets, without widening it.
    #[must_use]
    pub fn find_latin1<'r, 't>(
        &'r self,
        text: &'t [u8],
        start: usize,
        config: ExecConfig,
    ) -> Matches<'r, 't, u8> {
        self.find_units(text, start, config, MatchScratch::default())
    }

    /// [`Regex::find_utf16`] over buffers a previous search handed back.
    #[must_use]
    pub fn find_utf16_with<'r, 't>(
        &'r self,
        text: &'t [u16],
        start: usize,
        config: ExecConfig,
        scratch: MatchScratch,
    ) -> Matches<'r, 't> {
        self.find_units(text, start, config, scratch)
    }

    /// [`Regex::find_latin1`] over buffers a previous search handed back.
    #[must_use]
    pub fn find_latin1_with<'r, 't>(
        &'r self,
        text: &'t [u8],
        start: usize,
        config: ExecConfig,
        scratch: MatchScratch,
    ) -> Matches<'r, 't, u8> {
        self.find_units(text, start, config, scratch)
    }

    /// One leftmost search for the first match at or after `start`, over
    /// `scratch` in place: whether a match exists, with its group offsets
    /// written into `out` (see [`crate::NO_OFFSET`]), and the backtrack
    /// steps explored. `anchored` admits only a match beginning at `start`,
    /// as [`Matches::anchored`] does. A miss leaves `out` unspecified.
    #[inline]
    pub fn first_offsets_into<U: Unit>(
        &self,
        text: &[U],
        start: usize,
        anchored: bool,
        config: ExecConfig,
        scratch: &mut MatchScratch,
        out: &mut Vec<u32>,
    ) -> (Result<bool, ExecError>, u64) {
        let (found, steps) = self.search_first(text, start, anchored, config.step_limit, scratch);
        if found == Ok(true) {
            scratch.last_match().write_offsets(out);
        }
        scratch.release_oversized();
        (found, steps)
    }

    /// One leftmost search for the first match at or after `start`, by
    /// whichever execution owns it, with the match's slots left in
    /// `scratch` for [`MatchScratch::last_match`] until the next search:
    /// whether a match exists and the backtrack steps explored. `anchored`
    /// admits only a match beginning at `start`. Nothing is allocated once
    /// the buffers exist, and nothing is copied; the host hands oversized
    /// buffers back with [`MatchScratch::release_oversized`] once it has
    /// read the slots.
    #[inline]
    pub fn search_first<U: Unit>(
        &self,
        text: &[U],
        start: usize,
        anchored: bool,
        step_limit: u64,
        scratch: &mut MatchScratch,
    ) -> (Result<bool, ExecError>, u64) {
        if let Some(buffers) = scratch.0.as_mut() {
            buffers.last = LastSlots::None;
        }
        let direct = if let Some((hit, steps)) =
            U::as_latin1(text).and_then(|bytes| self.test_whole_latin1(bytes, start))
        {
            if steps > step_limit {
                return (Err(ExecError::StepLimitExceeded), step_limit + 1);
            }
            Some((Ok(hit.then_some([0, text.len() as u64])), steps))
        } else {
            self.complete_literal()
                .map(|literal| self.literal_range(literal, text, start, anchored, step_limit == 0))
        };
        if let Some((found, steps)) = direct {
            return (
                found.map(|range| {
                    let Some(range) = range else { return false };
                    let buffers = scratch.0.get_or_insert_with(Box::default);
                    buffers.literal = range;
                    buffers.last = LastSlots::Literal;
                    true
                }),
                steps,
            );
        }
        self.search_first_matcher(text, start, anchored, step_limit, scratch)
    }

    /// Decide a capture-free alternation anchored to the entire Latin-1
    /// subject, without matcher scratch. A hit covers exactly `0..text.len()`.
    /// The second word is the exact work charge. Other patterns return `None`.
    #[inline]
    pub fn test_whole_latin1(&self, text: &[u8], start: usize) -> Option<(bool, u64)> {
        let set = self.anchored_literals.as_ref()?;
        Some(if start == 0 {
            set.lookup(text)
        } else {
            (false, 0)
        })
    }

    fn search_first_matcher<U: Unit>(
        &self,
        text: &[U],
        start: usize,
        anchored: bool,
        step_limit: u64,
        scratch: &mut MatchScratch,
    ) -> (Result<bool, ExecError>, u64) {
        let execution = self.native_execution::<U>();
        if let Execution::Native(code) = execution
            && let Some(found) =
                self.native_first_window(text, start, anchored, step_limit, scratch, code)
        {
            return found;
        }
        let config = ExecConfig { step_limit };
        let mut matches = self.begin_units(text, start, config, std::mem::take(scratch), execution);
        matches.anchored = anchored;
        let found = match matches.advance() {
            None => Ok(false),
            Some(found) => found.map(|()| true),
        };
        let steps = matches.steps_executed;
        if found == Ok(true) {
            matches.scratch.last = matches
                .execution
                .last_slots(self.program.capture_slot_count());
        }
        *scratch = matches.into_scratch_kept();
        (found, steps)
    }

    fn complete_literal(&self) -> Option<&RequiredLiteral> {
        self.program
            .required_literal
            .as_ref()
            .filter(|literal| literal.is_complete())
    }

    /// Whether the program can begin at this exact code-unit position.
    fn may_start_at<U: Unit>(&self, text: &[U], pos: usize) -> bool {
        let program = &self.program;
        if pos > text.len() || (program.start_anchored && pos > 0) {
            return false;
        }
        program.prefilter.as_ref().is_none_or(|pf| {
            pos < text.len() && pf.cp_may_start(decode_at(text, pos, program.unicode).0)
        })
    }

    /// First-match search whose machine code can decide all candidates in
    /// one window. Sticky and start-anchored searches admit one start.
    /// Without a required literal, the whole remaining subject fits in one
    /// window. A first-set filter skips impossible starts within that window.
    #[inline]
    fn native_first_window<U: Unit>(
        &self,
        text: &[U],
        start: usize,
        anchored: bool,
        step_limit: u64,
        scratch: &mut MatchScratch,
        code: &NativeCode,
    ) -> Option<(Result<bool, ExecError>, u64)> {
        let program = &self.program;
        let exact = anchored || program.start_anchored;
        if !exact && program.required_literal.is_some() {
            return None;
        }
        let pos = search_start(text, start, program.unicode);
        let window = if !exact && let Some(filter) = &program.prefilter {
            let Some(window) = native::first_set_window(text, pos, filter) else {
                return Some((Ok(false), 0));
            };
            window
        } else {
            let admitted = if anchored {
                self.may_start_at(text, pos)
            } else if program.start_anchored {
                pos == 0
                    && program
                        .prefilter
                        .as_ref()
                        .is_none_or(|pf| pos < text.len() && pf.cp_may_start(text[pos].into()))
            } else {
                pos <= text.len()
            };
            if !admitted {
                return Some((Ok(false), 0));
            }
            Window {
                start: pos,
                end: if exact { pos } else { text.len() },
                filter: false,
            }
        };
        let buffers = scratch.0.get_or_insert_with(Box::default);
        let mut budget = step_limit;
        let outcome = native::search(
            code,
            program,
            text,
            window,
            &mut budget,
            &mut buffers.native,
        );
        let steps = step_limit - budget;
        let found = match outcome {
            Outcome::Match => {
                buffers.last = LastSlots::Native(program.capture_slot_count());
                (Ok(true), steps)
            }
            Outcome::Exhausted(_) => (Ok(false), steps),
            // The interpreter counts the step that overran the budget.
            Outcome::StepLimit => (Err(ExecError::StepLimitExceeded), steps.saturating_add(1)),
        };
        Some(found)
    }

    #[inline]
    fn find_units<'r, 't, U: Unit>(
        &'r self,
        text: &'t [U],
        start: usize,
        config: ExecConfig,
        scratch: MatchScratch,
    ) -> Matches<'r, 't, U> {
        let literal = self.complete_literal();
        let execution = if let Some(literal) = literal {
            Execution::Literal(literal)
        } else {
            self.native_execution::<U>()
        };
        self.begin_units(text, start, config, scratch, execution)
    }

    #[inline]
    fn native_execution<U: Unit>(&self) -> Execution<'_> {
        self.native
            .code::<U>(&self.program)
            .map_or(Execution::Interpreted, |code| {
                code.prepare();
                Execution::Native(code)
            })
    }

    fn begin_units<'r, 't, U: Unit>(
        &'r self,
        text: &'t [U],
        start: usize,
        config: ExecConfig,
        scratch: MatchScratch,
        execution: Execution<'r>,
    ) -> Matches<'r, 't, U> {
        let mut scratch = scratch.0.unwrap_or_default();
        scratch.native_state = None;
        scratch.last = LastSlots::None;
        Matches {
            regex: self,
            text,
            next_start: search_start(text, start, self.program.unicode),
            config,
            anchored: false,
            done: false,
            steps_executed: 0,
            scratch,
            execution,
        }
    }

    /// A search pinned to one tier: the interpreter (`code: None`) or the
    /// given machine code of this regex's program.
    #[cfg(test)]
    pub(crate) fn find_on_tier<'r, 't, U: Unit>(
        &'r self,
        text: &'t [U],
        start: usize,
        config: ExecConfig,
        code: Option<&'r NativeCode>,
    ) -> Matches<'r, 't, U> {
        if let Some(code) = code {
            code.prepare();
        }
        Matches {
            regex: self,
            text,
            next_start: search_start(text, start, self.program.unicode),
            config,
            anchored: false,
            done: false,
            steps_executed: 0,
            scratch: Box::default(),
            execution: code.map_or(Execution::Interpreted, Execution::Native),
        }
    }

    /// The lowered program.
    #[cfg(test)]
    pub(crate) fn program(&self) -> &Program {
        &self.program
    }

    /// Render the lowered program as a human-readable listing.
    ///
    /// A diagnostic surface for tooling (the measurement harness dumps it to
    /// explain which scan strategy a pattern chose); the exact text carries no
    /// stability promise.
    #[must_use]
    pub fn describe(&self) -> String {
        self.program.describe()
    }
}

/// How the leftmost search advances between candidate start positions.
///
/// Resolved once from the compiled program, so the per-candidate path is a
/// single dispatch rather than a chain of option tests.
enum Scan<'p> {
    /// Only the search's own position is a candidate: an anchored search.
    Exact,
    /// Every position is a candidate; the matcher decides.
    Unfiltered,
    /// Only offset 0 can match.
    Anchored,
    /// Candidates are the starts within a required literal's offset window
    /// of one of its occurrences.
    Literal(&'p crate::program::RequiredLiteral),
    /// Candidates are the positions whose code point can begin a match.
    FirstSet(&'p crate::program::Prefilter),
}

/// One authoritative execution plan, selected before acquiring search scratch.
/// Explicit test-tier searches exclude literal completion to keep an oracle.
#[derive(Debug, Clone, Copy)]
enum Execution<'r> {
    Literal(&'r RequiredLiteral),
    Native(&'r NativeCode),
    Interpreted,
}

impl Execution<'_> {
    fn last_slots(self, count: usize) -> LastSlots {
        match self {
            Self::Literal(_) => LastSlots::Literal,
            Self::Native(_) => LastSlots::Native(count),
            Self::Interpreted => LastSlots::Interpreted(count),
        }
    }
}

/// Lending search over successive matches of a [`Regex`] in a subject of UTF-16
/// units or Latin-1 bytes.
///
/// Each next result borrows matcher scratch. Collection owns offsets before
/// the host allocates or reenters. Resource exhaustion stays an explicit error.
#[derive(Debug)]
pub struct Matches<'r, 't, U: Unit = u16> {
    regex: &'r Regex,
    text: &'t [U],
    next_start: usize,
    config: ExecConfig,
    /// Every match begins exactly where the search stands.
    anchored: bool,
    done: bool,
    steps_executed: u64,
    scratch: Box<Buffers>,
    /// The complete scan, compiled matcher or interpreted matcher for this search.
    execution: Execution<'r>,
}

impl<U: Unit> Matches<'_, '_, U> {
    /// Restrict every match to begin exactly where the search stands, as a
    /// sticky (`y`) RegExp requires: each result tries that one candidate,
    /// and the first failing candidate ends the search without scanning
    /// ahead for a later start.
    #[must_use]
    pub fn anchored(mut self, anchored: bool) -> Self {
        self.anchored = anchored;
        self
    }

    /// Whether a match may begin at `pos`: within the subject, nowhere a
    /// start anchor rules out, and under a prefilter at a code point that
    /// can begin one. A prefilter exists only for a pattern that cannot
    /// match the empty string, so the subject's end never qualifies then.
    fn may_start_at(&self, pos: usize) -> bool {
        self.regex.may_start_at(self.text, pos)
    }

    /// Number of backtrack points explored by this search so far.
    #[must_use]
    pub fn steps_executed(&self) -> u64 {
        self.steps_executed
    }

    /// Collect at most `max_matches` remaining matches into one capture arena.
    pub fn collect_batch(&mut self, mut max_matches: usize) -> Result<MatchBatch, ExecError> {
        let regex = self.regex;
        let mut batch = MatchBatch::new(regex.program.capture_slot_count());
        while max_matches > 0 {
            let Some(found) = self.advance() else { break };
            found?;
            batch.push(self.current_slots(), &regex.program.names);
            max_matches -= 1;
        }
        Ok(batch)
    }

    /// Collect only the next match, retaining no names or arena on a miss.
    #[inline]
    pub fn collect_first(&mut self) -> Result<Option<MatchRecord>, ExecError> {
        let regex = self.regex;
        self.advance()
            .map(|found| {
                found?;
                Ok(MatchRecord::new(self.current_slots(), &regex.program.names))
            })
            .transpose()
    }

    /// Find only the next match and write its group offsets into `out`
    /// (see [`crate::NO_OFFSET`]), allocating nothing once `out` has room:
    /// `Ok(false)` on a miss, which leaves `out` unspecified.
    #[inline]
    pub fn first_offsets(&mut self, out: &mut Vec<u32>) -> Result<bool, ExecError> {
        match self.advance() {
            None => Ok(false),
            Some(found) => {
                found?;
                self.current_slots().write_offsets(out);
                Ok(true)
            }
        }
    }

    /// The next match's slots, read in place until the search moves on.
    /// A later miss preserves the last successful slots for
    /// [`Self::into_scratch_kept`].
    #[inline]
    pub fn next_slots(&mut self) -> Option<Result<MatchSlots<'_>, ExecError>> {
        if self.done {
            return None;
        }
        self.scratch.retain_last(&self.regex.program);
        match self.advance()? {
            Ok(()) => {
                if self.regex.program.group_count == 0
                    && !matches!(self.execution, Execution::Literal(_))
                {
                    let range = self.current_slots().range();
                    self.scratch.literal = [range.start as u64, range.end as u64];
                    self.scratch.last = LastSlots::Literal;
                    return Some(Ok(MatchSlots(Slots::Encoded(&self.scratch.literal))));
                }
                self.scratch.last = self
                    .execution
                    .last_slots(self.regex.program.capture_slot_count());
                Some(Ok(MatchSlots(self.current_slots())))
            }
            Err(error) => Some(Err(error)),
        }
    }

    /// End the search and hand its matcher buffers back with the last match
    /// delivered by [`Self::next_slots`] kept in them, oversized or not, for
    /// [`MatchScratch::last_match`]; the host hands oversized buffers back
    /// with [`MatchScratch::release_oversized`] once it has read them.
    #[must_use]
    pub fn into_scratch_kept(self) -> MatchScratch {
        MatchScratch(Some(self.scratch))
    }

    /// End the search and hand its matcher buffers back for the next one.
    #[must_use]
    pub fn into_scratch(self) -> MatchScratch {
        if self.scratch.is_oversized() {
            MatchScratch::default()
        } else {
            MatchScratch(Some(self.scratch))
        }
    }

    /// Prepare this search's native matcher inputs once, on its first native
    /// window; later windows reuse them. The prepared state borrows the boxed
    /// scratch, which keeps its address for the whole search.
    #[inline]
    fn prepared_native(&mut self, code: &NativeCode) {
        if self.scratch.native_state.is_none() {
            self.scratch.native_state = Some(native::prepare(
                code,
                &self.regex.program,
                self.text,
                &mut self.scratch.native,
            ));
        }
    }

    #[inline]
    fn native_window(&mut self, code: &NativeCode, window: Window, budget: &mut u64) -> Outcome {
        self.prepared_native(code);
        native::run_window(
            code,
            self.scratch.native_state.as_mut().unwrap(),
            window,
            budget,
        )
    }

    /// [`Self::advance_native`] of a search with a single candidate start: a
    /// sticky search tries only where it stands and a start-anchored program
    /// only offset 0, so one window decides it, without the scan state the
    /// general loop keeps.
    #[inline(never)]
    fn advance_native_once(&mut self, code: &NativeCode) -> Option<Result<(), ExecError>> {
        let pos = self.next_start;
        let admitted = if self.anchored {
            self.may_start_at(pos)
        } else {
            let program = &self.regex.program;
            pos == 0
                && program.prefilter.as_ref().is_none_or(|pf| {
                    pos < self.text.len() && pf.cp_may_start(self.text[pos].into())
                })
        };
        self.done = true;
        if !admitted {
            return None;
        }
        let window = Window {
            start: pos,
            end: pos,
            filter: false,
        };
        let remaining = self.config.step_limit.saturating_sub(self.steps_executed);
        let mut budget = remaining;
        let outcome = self.native_window(code, window, &mut budget);
        self.steps_executed = self.steps_executed.saturating_add(remaining - budget);
        match outcome {
            Outcome::Match => {
                let range = self.current_slots().range();
                self.next_start = if range.end > range.start {
                    range.end
                } else {
                    range.start + 1
                };
                self.done = false;
                Some(Ok(()))
            }
            Outcome::Exhausted(_) => None,
            // The interpreter counts the step that overran the budget.
            Outcome::StepLimit => {
                self.steps_executed = self.steps_executed.saturating_add(1);
                Some(Err(ExecError::StepLimitExceeded))
            }
        }
    }

    /// The next match by the program's machine code: the leftmost search
    /// picks candidate windows exactly as the interpreter's loop picks
    /// candidates, and the code runs each window.
    #[inline(never)]
    fn advance_native(&mut self, code: &NativeCode) -> Option<Result<(), ExecError>> {
        let len = self.text.len();
        let mut pos = self.next_start;
        loop {
            let program = &self.regex.program;
            let window = if self.anchored {
                if !self.may_start_at(pos) {
                    break;
                }
                Window {
                    start: pos,
                    end: pos,
                    filter: false,
                }
            } else if program.start_anchored {
                if pos > 0 {
                    break;
                }
                if let Some(pf) = &program.prefilter
                    && !(pos < len && pf.cp_may_start(self.text[pos].into()))
                {
                    break;
                }
                Window {
                    start: 0,
                    end: 0,
                    filter: false,
                }
            } else if let Some(lit) = &program.required_literal {
                // Every start from the earliest the occurrence admits up to
                // the last one it admits; later starts need a later
                // occurrence.
                let Some(at) = lit.find(self.text, pos.saturating_add(lit.min_offset)) else {
                    break;
                };
                pos = pos.max(at - lit.max_offset.min(at));
                Window {
                    start: pos,
                    end: at - lit.min_offset,
                    filter: false,
                }
            } else if let Some(filter) = &program.prefilter {
                let Some(window) = native::first_set_window(self.text, pos, filter) else {
                    break;
                };
                window
            } else {
                Window {
                    start: pos,
                    end: len,
                    filter: false,
                }
            };
            if window.start > len {
                break;
            }
            let remaining = self.config.step_limit.saturating_sub(self.steps_executed);
            let mut budget = remaining;
            let outcome = self.native_window(code, window, &mut budget);
            self.steps_executed = self.steps_executed.saturating_add(remaining - budget);
            match outcome {
                Outcome::Match => {
                    let range = self.current_slots().range();
                    let (start, end) = (range.start, range.end);
                    self.next_start = if end > start { end } else { start + 1 };
                    return Some(Ok(()));
                }
                Outcome::Exhausted(_) if self.anchored => break,
                Outcome::Exhausted(next) => pos = next,
                // The interpreter counts the step that overran the budget.
                Outcome::StepLimit => {
                    self.steps_executed = self.steps_executed.saturating_add(1);
                    self.done = true;
                    return Some(Err(ExecError::StepLimitExceeded));
                }
            }
            if pos > len {
                break;
            }
        }
        self.done = true;
        None
    }
}

impl<U: Unit> Matches<'_, '_, U> {
    /// Advance one match. Its borrowed capture view expires before the next call.
    #[allow(
        clippy::should_implement_trait,
        reason = "Each result borrows the search until its next attempt."
    )]
    pub fn next(&mut self) -> Option<Result<Match<'_>, ExecError>> {
        match self.advance()? {
            Ok(()) => Some(Ok(Match::from_slots(
                &self.regex.program.names,
                self.current_slots(),
            ))),
            Err(error) => Some(Err(error)),
        }
    }

    #[inline]
    fn current_slots(&self) -> Slots<'_> {
        let count = self.regex.program.capture_slot_count();
        match self.execution {
            Execution::Literal(_) => Slots::Encoded(&self.scratch.literal),
            Execution::Native(_) => Slots::Encoded(&self.scratch.native.captures()[..count]),
            Execution::Interpreted => {
                Slots::Interpreted(&self.scratch.interpreter.captures()[..count])
            }
        }
    }

    fn advance(&mut self) -> Option<Result<(), ExecError>> {
        if self.done {
            return None;
        }
        match self.execution {
            Execution::Literal(literal) => self.advance_literal(literal),
            Execution::Native(code) if self.anchored || self.regex.program.start_anchored => {
                self.advance_native_once(code)
            }
            Execution::Native(code) => self.advance_native(code),
            Execution::Interpreted => self.advance_interpreted(),
        }
    }
}

impl<U: Unit> Matches<'_, '_, U> {
    /// The next match by the interpreter.
    #[inline(never)]
    fn advance_interpreted(&mut self) -> Option<Result<(), ExecError>> {
        let program = &self.regex.program;
        let unicode = program.unicode;
        let input = Input::new(self.text, unicode);
        let mut pos = self.next_start;
        let mut repeat = backtrack::RepeatScan::default();
        // Resolve the scan strategy once per call rather than re-testing it at
        // every candidate position.
        let scan = if self.anchored {
            Scan::Exact
        } else if program.start_anchored {
            Scan::Anchored
        } else if let Some(lit) = &program.required_literal {
            Scan::Literal(lit)
        } else if let Some(pf) = &program.prefilter {
            Scan::FirstSet(pf)
        } else {
            Scan::Unfiltered
        };
        loop {
            match scan {
                Scan::Exact => {
                    if !self.may_start_at(pos) {
                        self.done = true;
                        return None;
                    }
                }
                Scan::Unfiltered => {}
                // A start-anchored pattern (`^` outside multiline) can only
                // match at offset 0: every later position fails the assertion
                // identically, so the whole search ends rather than retrying
                // each one.
                Scan::Anchored => {
                    if pos > 0 {
                        self.done = true;
                        return None;
                    }
                    // The one candidate must still begin with a code point
                    // that can start a match; a prefilter exists only for a
                    // pattern that cannot match the empty string, so an empty
                    // subject fails too.
                    if let Some(pf) = &program.prefilter {
                        let starts = pos < self.text.len()
                            && pf.cp_may_start(decode_at(self.text, pos, unicode).0);
                        if !starts {
                            self.done = true;
                            return None;
                        }
                    }
                }
                // A match starting at `pos` or later holds the literal at
                // `pos + min_offset` or later, so the first such occurrence `at`
                // rules out every start before `at - max_offset`: a match there
                // would need an earlier occurrence. Jump to that start.
                Scan::Literal(lit) => {
                    match lit.find(self.text, pos.saturating_add(lit.min_offset)) {
                        Some(at) => {
                            let earliest = at - lit.max_offset.min(at);
                            if earliest > pos {
                                pos = search_start(self.text, earliest, unicode);
                            }
                        }
                        // No further occurrence, so no further match. Step past
                        // the end so the terminator below fires.
                        None => pos = self.text.len() + 1,
                    }
                }
                // First-set prefilter: skip positions that cannot start a match.
                Scan::FirstSet(pf) => {
                    if let Some(unit) = pf.single() {
                        // Single-literal fast path: a vectorizable equality scan for
                        // the one code unit that can begin a match. A unit too
                        // wide for the subject never occurs in it.
                        match U::narrow(unit).and_then(|unit| {
                            self.text.get(pos..).and_then(|t| U::position(t, unit))
                        }) {
                            Some(off) => pos += off,
                            // No further occurrence: a single-literal prefilter means
                            // every match must consume that unit, so no match remains.
                            // Step past the end so the terminator below fires (rather
                            // than clamping to `len`, which would oscillate with
                            // `advance_scan`).
                            None => pos = self.text.len() + 1,
                        }
                    } else if unicode {
                        while pos < self.text.len() {
                            let (cp, _) = decode_at(self.text, pos, unicode);
                            if pf.cp_may_start(cp) {
                                break;
                            }
                            pos = advance_scan(self.text, pos, unicode);
                        }
                    } else if let (Some(bytes), Some(few)) =
                        (U::as_latin1(self.text), pf.few_latin1())
                    {
                        // A one-byte subject and at most three bytes that can
                        // start a match: a vectorized search for any of them.
                        let rest = bytes.get(pos..).unwrap_or(&[]);
                        let found = match *few {
                            [a] => memchr::memchr(a, rest),
                            [a, b] => memchr::memchr2(a, b, rest),
                            [a, b, c] => memchr::memchr3(a, b, c, rest),
                            _ => unreachable!("a prefilter holds one to three bytes"),
                        };
                        pos = found.map_or(self.text.len(), |offset| pos + offset);
                    } else {
                        // Non-Unicode: a code unit is a code point, so the scan is a
                        // tight single-step loop with no surrogate decode.
                        while pos < self.text.len() && !pf.cp_may_start(self.text[pos].into()) {
                            pos += 1;
                        }
                    }
                    // All paths admitted by this filter must consume a unit.
                    // An attempt at the end could only waste a budget step.
                    if pos >= self.text.len() {
                        self.done = true;
                        return None;
                    }
                }
            }
            if pos > self.text.len() {
                self.done = true;
                return None;
            }
            let remaining = self.config.step_limit.saturating_sub(self.steps_executed);
            let (attempt, steps) = backtrack::attempt(
                &self.regex.program,
                &input,
                pos,
                ExecConfig {
                    step_limit: remaining,
                },
                &mut self.scratch.interpreter,
                &mut repeat,
            );
            self.steps_executed = self.steps_executed.saturating_add(steps);
            match attempt {
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
                Ok(true) => {
                    let end = self.current_slots().range().end;
                    self.next_start = if end > pos {
                        end
                    } else {
                        advance_scan(self.text, pos, unicode)
                    };
                    return Some(Ok(()));
                }
                Ok(false) if self.anchored => {
                    self.done = true;
                    return None;
                }
                Ok(false) => {
                    // When the unique leading consumer is a possessive `min >= 1`
                    // repeat, every prefilter-positive position in the current run
                    // fails identically, so skip the whole run in one step rather
                    // than retrying each interior position (O(run²) -> O(run)).
                    if let (true, Some(pf)) = (program.lead_possessive_run, &program.prefilter) {
                        let mut e = advance_scan(self.text, pos, unicode);
                        if unicode {
                            while e < self.text.len() {
                                let (cp, _) = decode_at(self.text, e, unicode);
                                if !pf.cp_may_start(cp) {
                                    break;
                                }
                                e = advance_scan(self.text, e, unicode);
                            }
                        } else {
                            while e < self.text.len() && pf.cp_may_start(self.text[e].into()) {
                                e += 1;
                            }
                        }
                        pos = e;
                    } else {
                        pos = advance_scan(self.text, pos, unicode);
                    }
                }
            }
        }
    }
}

/// The candidate a search from `start` tries first. Under Unicode semantics
/// an offset between the halves of a surrogate pair names the character the
/// pair encodes, so the search begins at the pair's lead.
fn search_start<U: Unit>(text: &[U], start: usize, unicode: bool) -> usize {
    if unicode
        && start > 0
        && start < text.len()
        && (0xDC00..=0xDFFF).contains(&text[start].widen())
        && (0xD800..=0xDBFF).contains(&text[start - 1].widen())
    {
        start - 1
    } else {
        start
    }
}

/// Decode the code point at `pos` (which must be `< text.len()`), returning it
/// and its code-unit width. Surrogate pairs combine only in unicode mode.
fn decode_at<U: Unit>(text: &[U], pos: usize, unicode: bool) -> (u32, usize) {
    let hi: u32 = text[pos].into();
    if unicode
        && (0xD800..=0xDBFF).contains(&hi)
        && let Some(&lo) = text.get(pos + 1)
        && let lo = Into::<u32>::into(lo)
        && (0xDC00..=0xDFFF).contains(&lo)
    {
        return (0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00), 2);
    }
    (hi, 1)
}

/// Advance a scan position by one code point (two units over a surrogate pair in
/// unicode mode) so the leftmost search makes progress.
fn advance_scan<U: Unit>(text: &[U], pos: usize, unicode: bool) -> usize {
    if unicode
        && let Some(&hi) = text.get(pos)
        && (0xD800..=0xDBFF).contains(&hi.widen())
        && let Some(&lo) = text.get(pos + 1)
        && (0xDC00..=0xDFFF).contains(&lo.widen())
    {
        return pos + 2;
    }
    pos + 1
}

#[cfg(test)]
mod iu_word_tests {
    use super::*;
    #[test]
    fn iu_class_w_extended() {
        let f = Flags {
            ignore_case: true,
            unicode: true,
            ..Default::default()
        };
        let text: Vec<u16> = "ſ".encode_utf16().collect();
        for (pat, expect) in [
            (r"\w", true),
            (r"\W", false),
            (r"[\W]", false),
            (r"[^\W]", true),
        ] {
            let units: Vec<u16> = pat.encode_utf16().collect();
            let re = Regex::compile_utf16(&units, f).unwrap();
            let m = re
                .find_utf16(&text, 0, ExecConfig::default())
                .next()
                .is_some();
            assert_eq!(m, expect, "{pat}");
        }
    }
}

#[cfg(test)]
#[path = "api/buffer_tests.rs"]
mod buffer_tests;

#[cfg(test)]
#[path = "api/anchored_tests.rs"]
mod anchored_tests;
