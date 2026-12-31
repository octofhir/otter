//! Backtracking executor — the primary matcher backend.
//!
//! This backend implements every ECMAScript matching feature exactly: capturing
//! groups, backreferences, lookahead, lookbehind, and precise greedy/lazy
//! quantifier priority. Alternatives and lookaround continuations use a single
//! explicit stack. Neither a long input nor a nested assertion consumes native
//! stack frames during execution. A host step budget
//! ([`crate::ExecConfig::step_limit`]) can end a search early with an error.
//!
//! # Contents
//! - [`attempt`] — try to match a program anchored at one start offset.
//! - [`RepeatScan`] — reuse a repeated atom's extent across candidate starts.
//!
//! # Invariants
//! - Greedy quantifiers explore the longer match first; lazy the shorter.
//! - Each backtrack point explored counts one step against the budget, while
//!   a linear forward match pays nothing per character.
//! - Reported positions are UTF-16 code-unit offsets.
//! - Assertions isolate alternatives at a stack boundary. Successful positive
//!   assertions commit capture writes to the enclosing undo log atomically.
//!
//! # Lookbehind
//! §22.2.2.4 evaluates a lookbehind body with direction -1. Lowering emits such
//! a body with its concatenations reversed and its capture saves swapped, and
//! the executor runs the whole region backwards: every atom consumes the input
//! immediately *before* the current position. Alternation order, quantifier
//! priority, and capture updates therefore follow the spec's right-to-left
//! traversal exactly, with no candidate-start scan.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-pattern-matching>

use smallvec::SmallVec;

use super::ExecConfig;
use crate::casefold::{ascii_other_case, canonicalize, fold_unicode};
use crate::classes::ClassSet;
use crate::cursor::{Input, Unit};
use crate::error::ExecError;
use crate::program::{Insn, Program, RepeatAtom};

/// Capture slots: `Some(pos)` once written, `None` if the group is unset.
///
/// A single instance is mutated in place for an entire match attempt. Rather
/// than snapshot the whole array onto the backtrack stack at every alternation
/// / quantifier split, each write is recorded in an undo log (see [`UndoLog`])
/// and rolled back when the matcher backtracks past it — so a split is O(1)
/// regardless of how many capture groups the pattern has. Inlining the common
/// case (up to three capturing groups — `slot_count <= 8`) keeps the array on
/// the stack with no heap traffic; wider patterns spill to the heap as a `Vec`.
type Caps = SmallVec<[Option<usize>; 8]>;

/// One recorded capture-slot write: `(slot, previous_value)`. Replaying the log
/// in reverse restores the slots to an earlier point.
type UndoEntry = (usize, Option<usize>);

/// Reusable per-attempt buffers.
///
/// The backtrack stack, undo log and capture slots are the same shape for
/// every match attempt, so a search that probes many start offsets keeps one
/// of each and resets them per attempt instead of allocating fresh buffers at
/// every offset, and a host keeps them for its next search
/// ([`crate::MatchScratch`]). Nested assertions share all three buffers.
#[derive(Debug, Default)]
pub(crate) struct Scratch {
    stack: Vec<Frame>,
    log: Vec<UndoEntry>,
    caps: Caps,
}

/// Backtrack frames and undo entries a host keeps between searches; a search
/// that grew past this many hands back empty buffers instead.
const RETAINED_ENTRIES: usize = 1024;

impl Scratch {
    /// Whether these buffers grew past what a host keeps between searches.
    pub(crate) fn is_oversized(&self) -> bool {
        self.stack.capacity() > RETAINED_ENTRIES || self.log.capacity() > RETAINED_ENTRIES
    }

    /// The capture slots of the last successful [`attempt`].
    pub(crate) fn captures(&self) -> &[Option<usize>] {
        &self.caps
    }
}

/// One entry per search. A fixed-width fused atom has no capture or assertion
/// effects. Starting anywhere inside its run reaches the same end. If there
/// was no possible retry, the smaller interval cannot admit one either. The
/// first continuation still runs and pays its normal cost on every attempt.
#[derive(Default)]
pub(crate) struct RepeatScan {
    pc: usize,
    start: usize,
    end: usize,
    no_retry: bool,
}

impl RepeatScan {
    #[inline]
    fn covers(&self, pc: usize, pos: usize, backward: bool) -> bool {
        self.pc == pc
            && if backward {
                self.start >= pos && pos > self.end
            } else {
                self.start <= pos && pos < self.end
            }
    }
}

/// Try to match `program` against `input` beginning exactly at code-unit offset
/// `at`. On success the filled capture slots are [`Scratch::captures`].
/// `scratch` is reused across successive attempts on the same subject to avoid
/// a per-attempt allocation.
pub(crate) fn attempt<U: Unit>(
    program: &Program,
    input: &Input<'_, U>,
    at: usize,
    config: ExecConfig,
    scratch: &mut Scratch,
    repeat: &mut RepeatScan,
) -> (Result<bool, ExecError>, u64) {
    let mut m = Matcher {
        program,
        input,
        steps: 0,
        step_limit: config.step_limit,
    };
    let Scratch { stack, log, caps } = scratch;
    let slots = program.slot_count();
    if caps.len() == slots {
        caps.fill(None);
    } else {
        caps.clear();
        caps.resize(slots, None);
    }
    // Seed the overall-match start; the lowering no longer emits a `Save(0)`.
    caps[0] = Some(at);
    let result = m.run(at, caps, stack, log, repeat);
    (result.map(|matched| matched.is_some()), m.steps)
}

struct Matcher<'p, 't, U: Unit> {
    program: &'p Program,
    input: &'p Input<'t, U>,
    steps: u64,
    step_limit: u64,
}

/// A pending alternative on the backtrack stack.
///
/// `log_mark` is the undo-log length at the moment this alternative was pushed;
/// resuming it first rolls the capture slots back to that point, undoing every
/// write the abandoned path made.
#[derive(Debug)]
struct Frame {
    pc: usize,
    pos: usize,
    log_mark: usize,
    resume: Resume,
}

/// How a popped [`Frame`] continues.
#[derive(Debug, Clone, Copy)]
enum Resume {
    /// Ordinary alternative: run the inner loop from `(pc, pos)`.
    At,
    /// One give-back step of a greedy fused repeat: `pos` is the length to try
    /// now; on resume, schedule the next-shorter length (down to `low`) before
    /// running the continuation at `pc`.
    RepeatGreedy { low: usize },
    /// One give-forward step of a lazy fused repeat: `pos` is the length to try
    /// now; on resume, schedule the next-longer length (up to `high`).
    RepeatLazy { high: usize },
    /// Continue after a successful assertion. Its marker separates the
    /// body's alternatives from the enclosing search. The saved direction
    /// belongs to the caller, independently of the assertion's direction.
    Assertion {
        outer: usize,
        backward: bool,
        negate: bool,
    },
}

fn restore_captures(caps: &mut Caps, log: &mut Vec<UndoEntry>, mark: usize) {
    while log.len() > mark {
        let (slot, old) = log.pop().unwrap();
        caps[slot] = old;
    }
}

/// Fold repeated writes inside an atomic assertion into its net changes.
/// The common case keeps the existing log in place. A quantified capture
/// can write the same slot for the whole remaining subject on each match,
/// so retaining its history at each outer iteration could be quadratic.
fn commit_assertion(caps: &mut Caps, log: &mut Vec<UndoEntry>, mark: usize) {
    if log.len() - mark <= caps.len() {
        return;
    }
    let updated = caps.clone();
    restore_captures(caps, log, mark);
    for (slot, &value) in updated.iter().enumerate() {
        if caps[slot] != value {
            log.push((slot, caps[slot]));
            caps[slot] = value;
        }
    }
}

impl<U: Unit> Matcher<'_, '_, U> {
    #[inline]
    fn charge_step(&mut self) -> Result<(), ExecError> {
        self.steps += 1;
        if self.steps > self.step_limit {
            return Err(ExecError::StepLimitExceeded);
        }
        Ok(())
    }

    /// Run the main program and its nested forward and backward assertions.
    fn run(
        &mut self,
        start: usize,
        caps: &mut Caps,
        stack: &mut Vec<Frame>,
        log: &mut Vec<UndoEntry>,
        repeat: &mut RepeatScan,
    ) -> Result<Option<usize>, ExecError> {
        stack.clear();
        log.clear();
        let mut assertion_base = 0;
        let mut backward = false;
        let mut frame = Frame {
            pc: 0,
            pos: start,
            log_mark: 0,
            resume: Resume::At,
        };

        let prog = self.program;
        loop {
            // Each attempted path costs one step. Returning to a caller
            // continues a path already charged before entering the assertion.
            if !matches!(frame.resume, Resume::Assertion { .. }) {
                self.charge_step()?;
            }
            restore_captures(caps, log, frame.log_mark);
            // For a fused-repeat give-back, chain the next length before running
            // the continuation, so the stack holds at most one give-back frame
            // per active repeat instead of one per matched character.
            match frame.resume {
                Resume::At | Resume::Assertion { .. } => {}
                Resume::RepeatGreedy { low } => {
                    if frame.pos != low {
                        let follow = repeat_follow(prog, frame.pc);
                        let next = self.retreat_rep(frame.pos, backward);
                        if let Some(pos) = self.give_back(follow, next, low, backward) {
                            stack.push(Frame {
                                pc: frame.pc,
                                pos,
                                log_mark: frame.log_mark,
                                resume: Resume::RepeatGreedy { low },
                            });
                        }
                    }
                }
                Resume::RepeatLazy { high } => {
                    if frame.pos != high {
                        let follow = repeat_follow(prog, frame.pc);
                        let next = self.advance_rep(frame.pos, backward);
                        if let Some(pos) = self.give_forward(follow, next, high, backward) {
                            stack.push(Frame {
                                pc: frame.pc,
                                pos,
                                log_mark: frame.log_mark,
                                resume: Resume::RepeatLazy { high },
                            });
                        }
                    }
                }
            }
            let (mut pc, mut pos) = (frame.pc, frame.pos);
            let mut accepted = loop {
                match &prog.insns[pc] {
                    // Top-level accept: record the overall-match end (the
                    // lowering no longer emits a `Save(1)`). `Match` is only the
                    // whole-pattern terminator, never reached with `end_anchor`.
                    Insn::Match => {
                        caps[1] = Some(pos);
                        break Some(pos);
                    }
                    // Lookaround-body terminator: the body simply has to have
                    // matched; where it ended is the assertion's business.
                    Insn::LookMatch => break Some(pos),
                    Insn::Char { cp: c, ignore_case } => match self.decode_dir(pos, backward) {
                        Some((cp, w)) if self.char_eq(*c, cp, *ignore_case) => {
                            pc += 1;
                            pos = step(pos, w, backward);
                        }
                        _ => break None,
                    },
                    Insn::CharSeq(seq) => {
                        let units = self.units();
                        let (lo, hi) = if backward {
                            match pos.checked_sub(seq.len()) {
                                Some(lo) => (lo, pos),
                                None => break None,
                            }
                        } else {
                            (pos, pos + seq.len())
                        };
                        if hi <= units.len() && U::eq_units(&units[lo..hi], seq) {
                            pc += 1;
                            pos = if backward { lo } else { hi };
                        } else {
                            break None;
                        }
                    }
                    Insn::AnyChar { dot_all } => match self.decode_dir(pos, backward) {
                        Some((cp, w)) if *dot_all || !is_line_terminator(cp) => {
                            pc += 1;
                            pos = step(pos, w, backward);
                        }
                        _ => break None,
                    },
                    Insn::Repeat {
                        atom,
                        min,
                        greedy,
                        possessive,
                        follow,
                    } => {
                        // Tight scan of the whole run, then a single chained
                        // give-back frame rather than a split per character.
                        //
                        // Code-point mode (`u`/`v`) decodes each repetition, so
                        // an atom of any width fuses; the scan reports both the
                        // maximal end and the position after exactly `min`
                        // repetitions, since a repetition is no longer a fixed
                        // number of code units.
                        if prog.unicode {
                            let Some((end, low)) =
                                self.scan_repeat_cp(atom, &prog.classes, pos, *min, backward)
                            else {
                                break None;
                            };
                            if *greedy {
                                if !*possessive && end != low {
                                    stack.push(Frame {
                                        pc: pc + 1,
                                        pos: self.retreat_rep(end, backward),
                                        log_mark: log.len(),
                                        resume: Resume::RepeatGreedy { low },
                                    });
                                }
                                pos = end;
                            } else {
                                if end != low {
                                    stack.push(Frame {
                                        pc: pc + 1,
                                        pos: self.advance_rep(low, backward),
                                        log_mark: log.len(),
                                        resume: Resume::RepeatLazy { high: end },
                                    });
                                }
                                pos = low;
                            }
                            pc += 1;
                            continue;
                        }
                        // Code-unit mode: every repetition is exactly one unit,
                        // so the scan is a tight loop with no decode and `min`
                        // repetitions are `min` units. The atom kind is matched
                        // once, outside the per-unit loop, so each loop is a
                        // single specialized test. `unit_at` reads the unit the
                        // next repetition would consume, which is the one before
                        // `end` when the region runs backwards.
                        let units = self.units();
                        let len = units.len();
                        let more = |end: usize| {
                            if backward { end > 0 } else { end < len }
                        };
                        let unit_at = |end: usize| units[if backward { end - 1 } else { end }];
                        let advance = |end: usize| if backward { end - 1 } else { end + 1 };
                        let cached = repeat.covers(pc, pos, backward);
                        let mut end = pos;
                        match atom {
                            _ if cached => end = repeat.end,
                            RepeatAtom::Char { cp, ignore_case } => {
                                let (cp, ic) = (*cp, *ignore_case);
                                while more(end) && self.char_eq(cp, unit_at(end).into(), ic) {
                                    end = advance(end);
                                }
                            }
                            RepeatAtom::Any { dot_all: true } => {
                                // Every unit matches. A lazy repeat can try its
                                // minimum without reading the rest of the input.
                                end = if backward { 0 } else { len };
                            }
                            RepeatAtom::Any { dot_all: false } => {
                                while more(end) && !is_line_terminator(unit_at(end).into()) {
                                    end = advance(end);
                                }
                            }
                            RepeatAtom::Class {
                                class,
                                negate,
                                ignore_case,
                            } => {
                                let set = &prog.classes[*class as usize];
                                let neg = *negate;
                                if *ignore_case {
                                    while more(end)
                                        && self.class_member(set, neg, unit_at(end).into(), true)
                                    {
                                        end = advance(end);
                                    }
                                } else {
                                    // Case-sensitive ASCII fast path: split the
                                    // 128-bit membership bitmap into two native
                                    // u64 halves so each per-unit test is a plain
                                    // shift-and-mask, no function call and no
                                    // 128-bit shift. Units at or above 128 fall
                                    // back to the range set.
                                    let lo = set.ascii_lo as u64;
                                    let hi = (set.ascii_lo >> 64) as u64;
                                    while more(end) {
                                        let u: u32 = unit_at(end).into();
                                        let in_set = if u < 64 {
                                            (lo >> u) & 1 != 0
                                        } else if u < 128 {
                                            (hi >> (u - 64)) & 1 != 0
                                        } else {
                                            set.code_points.contains(u)
                                        };
                                        if in_set == neg {
                                            break;
                                        }
                                        end = advance(end);
                                    }
                                }
                            }
                        }
                        let matched = pos.abs_diff(end);
                        if matched < *min as usize {
                            break None;
                        }
                        let low = step(pos, *min as usize, backward);
                        let retry = if end == low || *possessive || (cached && repeat.no_retry) {
                            None
                        } else if *greedy {
                            self.give_back(*follow, step(end, 1, !backward), low, backward)
                        } else {
                            self.give_forward(*follow, advance(low), end, backward)
                        };
                        // Keep substantial scans across short intervening
                        // tokens. A later failed search may narrow the interval
                        // on which absence of a retry has been proved.
                        if matched >= 32 && (!cached || (retry.is_none() && !repeat.no_retry)) {
                            *repeat = RepeatScan {
                                pc,
                                start: pos,
                                end,
                                no_retry: retry.is_none(),
                            };
                        }
                        if let Some(at) = retry {
                            stack.push(Frame {
                                pc: pc + 1,
                                pos: at,
                                log_mark: log.len(),
                                resume: if *greedy {
                                    Resume::RepeatGreedy { low }
                                } else {
                                    Resume::RepeatLazy { high: end }
                                },
                            });
                        }
                        pos = if *greedy { end } else { low };
                        pc += 1;
                    }
                    Insn::Class {
                        class,
                        negate,
                        ignore_case,
                    } => match self.decode_dir(pos, backward) {
                        Some((cp, w))
                            if self.class_member(
                                &prog.classes[*class as usize],
                                *negate,
                                cp,
                                *ignore_case,
                            ) =>
                        {
                            pc += 1;
                            pos = step(pos, w, backward);
                        }
                        _ => break None,
                    },
                    Insn::Fail => break None,
                    Insn::Jump(t) => pc = *t,
                    Insn::Split(a, b) => {
                        // O(1): record where to resume and the undo-log mark to
                        // roll back to, instead of cloning the whole slot array.
                        stack.push(Frame {
                            pc: *b,
                            pos,
                            log_mark: log.len(),
                            resume: Resume::At,
                        });
                        pc = *a;
                    }
                    Insn::Save(slot) => {
                        let slot = *slot;
                        // Slots 0/1 (the overall match bounds) are written once
                        // by the outermost saves bracketing the whole pattern —
                        // never inside a loop or alternation — so they are never
                        // restored and need no undo entry.
                        if slot > 1 {
                            log.push((slot, caps[slot]));
                        }
                        caps[slot] = Some(pos);
                        pc += 1;
                    }
                    Insn::SetMark(slot) => {
                        let slot = *slot;
                        log.push((slot, caps[slot]));
                        caps[slot] = Some(pos);
                        pc += 1;
                    }
                    Insn::ClearCapture(index) => {
                        let g = *index as usize;
                        log.push((2 * g, caps[2 * g]));
                        caps[2 * g] = None;
                        log.push((2 * g + 1, caps[2 * g + 1]));
                        caps[2 * g + 1] = None;
                        pc += 1;
                    }
                    Insn::CheckProgress(slot) => {
                        if caps[*slot] == Some(pos) {
                            break None;
                        }
                        pc += 1;
                    }
                    Insn::AssertStart { multiline } => {
                        if self.at_start(pos, *multiline) {
                            pc += 1;
                        } else {
                            break None;
                        }
                    }
                    Insn::AssertEnd { multiline } => {
                        if self.at_end(pos, *multiline) {
                            pc += 1;
                        } else {
                            break None;
                        }
                    }
                    Insn::WordBoundary {
                        invert,
                        ignore_case,
                    } => {
                        if self.word_boundary(pos, *ignore_case) != *invert {
                            pc += 1;
                        } else {
                            break None;
                        }
                    }
                    Insn::BackRef {
                        indices,
                        ignore_case,
                    } => match self.match_backref(indices, pos, caps, *ignore_case, backward) {
                        Some(next) => {
                            pc += 1;
                            pos = next;
                        }
                        None => break None,
                    },
                    Insn::Look {
                        negate,
                        behind,
                        entry,
                    } => {
                        self.charge_step()?;
                        stack.push(Frame {
                            pc: pc + 1,
                            pos,
                            log_mark: log.len(),
                            resume: Resume::Assertion {
                                outer: assertion_base,
                                backward,
                                negate: *negate,
                            },
                        });
                        assertion_base = stack.len();
                        backward = *behind;
                        pc = *entry;
                    }
                }
            };

            loop {
                if accepted.is_none() && stack.len() > assertion_base {
                    frame = stack.pop().unwrap();
                    break;
                }
                if assertion_base == 0 {
                    return Ok(accepted);
                }
                // An assertion is atomic. Discard even untried alternatives
                // on success, then resume at the caller's original position.
                stack.truncate(assertion_base);
                frame = stack.pop().unwrap();
                let Resume::Assertion {
                    outer,
                    backward: direction,
                    negate,
                } = frame.resume
                else {
                    unreachable!("assertion boundary must point to its continuation")
                };
                assertion_base = outer;
                backward = direction;
                if accepted.is_some() != negate {
                    if !negate {
                        commit_assertion(caps, log, frame.log_mark);
                        frame.log_mark = log.len();
                    }
                    break;
                }
                // Propagate failure to the enclosing region. Its next
                // alternative or negative success restores the capture log.
                accepted = None;
            }
        }
    }

    // --- Input helpers -------------------------------------------------------

    fn units(&self) -> &[U] {
        self.input.units()
    }

    /// Scan a fused repeat in code-point mode.
    ///
    /// Consumes the atom as many times as it matches, returning the maximal end
    /// position together with the position reached after exactly `min`
    /// repetitions — the shortest length the repeat may give back to. Returns
    /// `None` when the atom cannot repeat `min` times, which fails the path.
    ///
    /// Under `u`/`v` a repetition is one *code point*, which may be one or two
    /// code units, so neither the repetition count nor the give-back floor can
    /// be derived from the consumed width; both are tracked here.
    fn scan_repeat_cp(
        &self,
        atom: &RepeatAtom,
        classes: &[ClassSet],
        pos: usize,
        min: u32,
        backward: bool,
    ) -> Option<(usize, usize)> {
        let mut end = pos;
        let mut low = pos;
        let mut count: u64 = 0;
        let min = u64::from(min);
        while let Some((cp, w)) = self.decode_dir(end, backward) {
            let matched = match atom {
                RepeatAtom::Char {
                    cp: target,
                    ignore_case,
                } => self.char_eq(*target, cp, *ignore_case),
                RepeatAtom::Any { dot_all } => *dot_all || !is_line_terminator(cp),
                RepeatAtom::Class {
                    class,
                    negate,
                    ignore_case,
                } => self.class_member(&classes[*class as usize], *negate, cp, *ignore_case),
            };
            if !matched {
                break;
            }
            end = step(end, w, backward);
            count += 1;
            if count == min {
                low = end;
            }
        }
        (count >= min).then_some((end, low))
    }

    /// The longest length from `at` down to `low` whose continuation may
    /// begin there by the repeat's follow set; `None` when none can.
    fn give_back(
        &self,
        follow: Option<u32>,
        mut at: usize,
        low: usize,
        backward: bool,
    ) -> Option<usize> {
        while !self.may_continue(follow, at, backward) {
            if at == low {
                return None;
            }
            at = self.retreat_rep(at, backward);
        }
        Some(at)
    }

    /// The shortest length from `at` up to `high` whose continuation may
    /// begin there by the repeat's follow set; `None` when none can.
    fn give_forward(
        &self,
        follow: Option<u32>,
        mut at: usize,
        high: usize,
        backward: bool,
    ) -> Option<usize> {
        while !self.may_continue(follow, at, backward) {
            if at == high {
                return None;
            }
            at = self.advance_rep(at, backward);
        }
        Some(at)
    }

    /// Whether a repeat's continuation may begin at `at`: some unit is left
    /// in the run direction and its follow set admits it.
    fn may_continue(&self, follow: Option<u32>, at: usize, backward: bool) -> bool {
        if follow.is_none() {
            return true;
        }
        let units = self.units();
        let unit = if backward {
            at.checked_sub(1).map(|index| units[index])
        } else {
            units.get(at).copied()
        };
        unit.is_some_and(|unit| self.program.may_follow(follow, unit.into()))
    }

    /// Move `p` one repetition back toward the start of a fused repeat's run —
    /// the give-back step. One code unit outside code-point mode, otherwise the
    /// width of the repetition that ended there.
    #[inline]
    fn retreat_rep(&self, p: usize, backward: bool) -> usize {
        if !self.input.is_code_point_mode() {
            return step(p, 1, !backward);
        }
        if backward {
            let w = self.decode(p).map_or(1, |(_, w)| w);
            p + w
        } else {
            let w = self.decode_back(p).map_or(1, |(_, w)| w);
            p - w
        }
    }

    /// Move `p` one repetition forward along a fused repeat's run — the
    /// give-forward step of a lazy repeat.
    #[inline]
    fn advance_rep(&self, p: usize, backward: bool) -> usize {
        if !self.input.is_code_point_mode() {
            return step(p, 1, backward);
        }
        let w = self.decode_dir(p, backward).map_or(1, |(_, w)| w);
        step(p, w, backward)
    }

    /// Decode the code point the next atom consumes at `pos`: the one starting
    /// there when running forwards, the one ending there when running backwards.
    fn decode_dir(&self, pos: usize, backward: bool) -> Option<(u32, usize)> {
        if backward {
            self.decode_back(pos)
        } else {
            self.decode(pos)
        }
    }

    /// Decode the code point ending just before `pos`, with its code-unit width.
    fn decode_back(&self, pos: usize) -> Option<(u32, usize)> {
        let cp = self.prev_codepoint(pos)?;
        Some((cp, if cp > 0xFFFF { 2 } else { 1 }))
    }

    /// Decode the code point at `pos`, returning it and its code-unit width.
    fn decode(&self, pos: usize) -> Option<(u32, usize)> {
        let units = self.units();
        let hi: u32 = (*units.get(pos)?).into();
        if self.input.is_code_point_mode()
            && (0xD800..=0xDBFF).contains(&hi)
            && let Some(&lo) = units.get(pos + 1)
            && let lo = Into::<u32>::into(lo)
            && (0xDC00..=0xDFFF).contains(&lo)
        {
            let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
            return Some((cp, 2));
        }
        Some((hi, 1))
    }

    /// The code point ending just before `pos` (for boundary / multiline tests).
    fn prev_codepoint(&self, pos: usize) -> Option<u32> {
        if pos == 0 {
            return None;
        }
        let units = self.units();
        let lo: u32 = units[pos - 1].into();
        if self.input.is_code_point_mode()
            && (0xDC00..=0xDFFF).contains(&lo)
            && pos >= 2
            && let hi = Into::<u32>::into(units[pos - 2])
            && (0xD800..=0xDBFF).contains(&hi)
        {
            let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
            return Some(cp);
        }
        Some(lo)
    }

    /// Case-fold canonical form for the current flags.
    fn canon(&self, cp: u32) -> u32 {
        canon(cp, self.program.unicode)
    }

    fn char_eq(&self, target: u32, cp: u32, ignore_case: bool) -> bool {
        char_eq(target, cp, ignore_case, self.program.unicode)
    }

    fn class_member(&self, set: &ClassSet, negate: bool, cp: u32, ignore_case: bool) -> bool {
        class_member(set, negate, cp, ignore_case, self.program.unicode)
    }

    fn at_start(&self, pos: usize, multiline: bool) -> bool {
        if pos == 0 {
            return true;
        }
        multiline && self.prev_codepoint(pos).is_some_and(is_line_terminator)
    }

    fn at_end(&self, pos: usize, multiline: bool) -> bool {
        if pos >= self.units().len() {
            return true;
        }
        multiline
            && self
                .decode(pos)
                .is_some_and(|(cp, _)| is_line_terminator(cp))
    }

    fn word_boundary(&self, pos: usize, ignore_case: bool) -> bool {
        // §22.2.2.7.3 — under `iu`, the word-character set also admits the
        // two non-ASCII code points whose simple case fold lands in the
        // ASCII word set: U+017F `ſ` (→ `s`) and U+212A K (→ `k`).
        let is_w = |cp: u32| {
            is_word(cp) || (ignore_case && self.program.unicode && matches!(cp, 0x017F | 0x212A))
        };
        let before = self.prev_codepoint(pos).is_some_and(is_w);
        let after = self.decode(pos).is_some_and(|(cp, _)| is_w(cp));
        before != after
    }

    /// Match the text previously captured by one of `groups`, returning the new
    /// position. If no candidate group participated, the backreference matches
    /// the empty string (succeeds).
    fn match_backref(
        &self,
        groups: &[u32],
        pos: usize,
        caps: &Caps,
        ignore_case: bool,
        backward: bool,
    ) -> Option<usize> {
        let Some((start, end)) = groups.iter().find_map(|group| {
            let g = *group as usize;
            match (
                caps.get(2 * g).copied().flatten(),
                caps.get(2 * g + 1).copied().flatten(),
            ) {
                (Some(s), Some(e)) => Some((s, e)),
                _ => None,
            }
        }) else {
            return Some(pos);
        };
        let len = end.saturating_sub(start);
        if len == 0 {
            return Some(pos);
        }
        let units = self.units();
        // Backwards, the referenced text must end at `pos` rather than start
        // there.
        let at = if backward { pos.checked_sub(len)? } else { pos };
        if at + len > units.len() {
            return None;
        }
        if self.input.is_code_point_mode() && !backward {
            // §22.2.2.9 — under `u`/`v` the backreference compares code
            // POINTS: a captured lone lead surrogate must not match the
            // lead half of a well-formed pair in the input.
            let mut i = start;
            let mut j = at;
            while i < end {
                let (ca, wa) = self.decode(i)?;
                // A pair straddling the capture's end reads as its lone
                // lead — the capture ends inside the pair.
                let (ca, wa) = if i + wa > end {
                    (units[i].into(), 1)
                } else {
                    (ca, wa)
                };
                let (cb, wb) = self.decode(j)?;
                let eq = ca == cb || (ignore_case && self.canon(ca) == self.canon(cb));
                if !eq {
                    return None;
                }
                i += wa;
                j += wb;
            }
            return Some(j);
        }
        for k in 0..len {
            let a: u32 = units[start + k].into();
            let b: u32 = units[at + k].into();
            let eq = a == b || (ignore_case && self.canon(a) == self.canon(b));
            if !eq {
                return None;
            }
        }
        Some(if backward { at } else { at + len })
    }
}

/// Move `pos` by `width` units in the region's direction.
fn step(pos: usize, width: usize, backward: bool) -> usize {
    if backward { pos - width } else { pos + width }
}

/// Case-fold canonical form of `cp` under the `unicode` rule.
fn canon(cp: u32, unicode: bool) -> u32 {
    if unicode {
        fold_unicode(cp)
    } else {
        canonicalize(cp)
    }
}

/// Whether code point `cp` matches the literal `target`, case-folded under
/// `ignore_case` by the `unicode` rule.
pub(crate) fn char_eq(target: u32, cp: u32, ignore_case: bool, unicode: bool) -> bool {
    cp == target || (ignore_case && canon(cp, unicode) == canon(target, unicode))
}

/// Whether code point `cp` matches a class test against `set`.
pub(crate) fn class_member(
    set: &ClassSet,
    negate: bool,
    cp: u32,
    ignore_case: bool,
    unicode: bool,
) -> bool {
    let inside = if cp < 128 {
        // ASCII fast path: an O(1) bitmap check. Both case-fold directions
        // for ASCII letters stay in ASCII, so the opposite-case probe covers
        // the unicode fold here too (a non-ASCII member can never fold into
        // the ASCII range).
        set.ascii_contains(cp) || (ignore_case && set.ascii_contains(ascii_other_case(cp)))
    } else {
        let mut m = set.code_points.contains(cp);
        if !m && ignore_case {
            m = set.code_points.contains(ascii_other_case(cp));
            if !m && unicode {
                m = set.code_points.contains(fold_unicode(cp));
            }
        }
        m
    };
    inside != negate
}

pub(crate) fn is_line_terminator(cp: u32) -> bool {
    matches!(cp, 0x0A | 0x0D | 0x2028 | 0x2029)
}

pub(crate) fn is_word(cp: u32) -> bool {
    matches!(cp,
        0x30..=0x39 | 0x41..=0x5A | 0x61..=0x7A | 0x5F)
}

/// The follow set of the fused repeat whose give-back frames resume at
/// `resume_pc`, the instruction after it.
fn repeat_follow(program: &Program, resume_pc: usize) -> Option<u32> {
    match resume_pc
        .checked_sub(1)
        .and_then(|pc| program.insns.get(pc))
    {
        Some(Insn::Repeat { follow, .. }) => *follow,
        _ => None,
    }
}
