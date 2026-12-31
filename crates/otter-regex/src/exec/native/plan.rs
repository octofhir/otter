//! Target-independent planning shared by the native emitters.
//!
//! # Contents
//! - [`Pred`] / [`High`] — a unit test as a low table plus a rule for the
//!   units the table does not cover.
//! - [`char_pred`], [`class_pred`], [`start_pred`], [`word_table`] — the unit
//!   tests of literals, classes, the start prefilter and `\b`.
//! - [`repeat_pred`] and [`byte_stops`] — the exact predicates and dense
//!   Latin-1 complements used by native repeats.
//! - [`fixed_width`] / [`targets`] — what runs of instructions an emitter may
//!   fuse.
//! - [`undo_needed`] — where a pending backtrack may subsequently need to
//!   restore the value a capture or loop-mark write replaces.
//! - [`redundant_capture_clears`] — resets that reach only already-unset slots.
//!
//! # Invariants
//! - Every table entry is the interpreter's own predicate evaluated on that
//!   unit, and every [`High`] rule agrees with it on every unit from `0x100`
//!   to `0xFFFF`.
//!
//! # See also
//! - [`super::backtrack`](crate::exec::backtrack) — the predicates mirrored.

use super::HighPred;
use crate::exec::backtrack::{char_eq, class_member, is_word};
use crate::program::{Insn, Prefilter, Program, RepeatAtom};

/// A unit test: membership of units below `0x100` by table, of the rest by
/// `high` (consulted only for two-byte subjects).
pub(super) struct Pred {
    pub(super) table: [u8; 256],
    pub(super) high: High,
}

/// Membership of a code unit at or above `0x100`.
pub(super) enum High {
    Never,
    Always,
    /// Within one of the inclusive ranges, inverted when `negate`.
    Ranges {
        ranges: Vec<(u32, u32)>,
        negate: bool,
    },
    /// Decided by [`super::high_member`].
    Call(HighPred),
}

/// A membership table over the units below `0x100`.
pub(super) fn table(member: impl Fn(u32) -> bool) -> [u8; 256] {
    core::array::from_fn(|unit| u8::from(member(unit as u32)))
}

/// The test of a literal, case-folded under `ignore_case`.
pub(super) fn char_pred(cp: u32, ignore_case: bool) -> Pred {
    let table = table(|unit| char_eq(cp, unit, ignore_case, false));
    let high = if !ignore_case {
        if cp > 0xFF {
            High::Ranges {
                ranges: vec![(cp, cp)],
                negate: false,
            }
        } else {
            High::Never
        }
    } else if cp < 0x80 {
        // Canonicalization never maps a non-ASCII unit onto an ASCII one.
        High::Never
    } else {
        High::Call(HighPred::Char { cp, ignore_case })
    };
    Pred { table, high }
}

/// The test of class `class` of `program`.
pub(super) fn class_pred(program: &Program, class: u32, negate: bool, ignore_case: bool) -> Pred {
    let set = &program.classes[class as usize];
    let table = table(|unit| class_member(set, negate, unit, ignore_case, false));
    let call = High::Call(HighPred::Class {
        class,
        negate,
        ignore_case,
    });
    if ignore_case {
        return Pred { table, high: call };
    }
    let ranges: Vec<(u32, u32)> = set
        .code_points
        .ranges()
        .iter()
        .map(|range| ((*range.start()).max(0x100), (*range.end()).min(0xFFFF)))
        .filter(|(lo, hi)| lo <= hi)
        .collect();
    let high = match ranges.as_slice() {
        [] if negate => High::Always,
        [] => High::Never,
        [(0x100, 0xFFFF)] if negate => High::Never,
        [(0x100, 0xFFFF)] => High::Always,
        _ if ranges.len() <= 4 => High::Ranges { ranges, negate },
        _ => call,
    };
    Pred { table, high }
}

/// The shared membership table of a fused repeat whose scalar lowering uses it.
pub(super) fn repeat_pred(program: &Program, atom: &RepeatAtom) -> Option<Pred> {
    match *atom {
        RepeatAtom::Char {
            cp,
            ignore_case: true,
        } => Some(char_pred(cp, true)),
        RepeatAtom::Class {
            class,
            negate,
            ignore_case,
        } => Some(class_pred(program, class, negate, ignore_case)),
        _ => None,
    }
}

/// Up to three bytes whose presence ends a repeat over a Latin-1 subject.
/// The empty list admits every byte. The emitter owns the subject width proof.
pub(super) struct ByteStops {
    bytes: [u8; 3],
    count: usize,
}

impl ByteStops {
    pub(super) fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.count]
    }
}

pub(super) fn byte_stops(atom: &RepeatAtom, pred: Option<&Pred>) -> Option<ByteStops> {
    if let RepeatAtom::Any { dot_all: false } = atom {
        return Some(ByteStops {
            bytes: [b'\n', b'\r', 0],
            count: 2,
        });
    }
    let mut stops = ByteStops {
        bytes: [0; 3],
        count: 0,
    };
    for (byte, &admitted) in pred?.table.iter().enumerate() {
        if admitted == 0 {
            *stops.bytes.get_mut(stops.count)? = byte as u8;
            stops.count += 1;
        }
    }
    Some(stops)
}

/// The test of the units that can begin a match.
pub(super) fn start_pred(prefilter: &Prefilter) -> Pred {
    Pred {
        table: table(|unit| prefilter.cp_may_start(unit)),
        high: if prefilter.may_start_above_latin1() {
            High::Call(HighPred::Start)
        } else {
            High::Never
        },
    }
}

/// Word characters among the units below `0x100`; no unit above is one in
/// code-unit mode.
pub(super) fn word_table() -> [u8; 256] {
    table(is_word)
}

/// Width in code units of a fixed-width consuming instruction.
pub(super) fn fixed_width(insn: &Insn) -> Option<usize> {
    match insn {
        Insn::Char { .. } | Insn::Class { .. } | Insn::AnyChar { .. } => Some(1),
        Insn::CharSeq(seq) => Some(seq.len()),
        _ => None,
    }
}

/// Instructions some branch or resume reaches other than by falling through.
pub(super) fn targets(program: &Program) -> Vec<bool> {
    let mut targets = vec![false; program.insns.len()];
    targets[0] = true;
    for (pc, insn) in program.insns.iter().enumerate() {
        match insn {
            Insn::Jump(target) => targets[*target] = true,
            Insn::Split(first, second) => {
                targets[*first] = true;
                targets[*second] = true;
            }
            Insn::Repeat { .. } => targets[pc + 1] = true,
            _ => {}
        }
    }
    targets
}

/// A conservative forward reachability proof from every instruction that
/// can push a frame. An alternate successor also stays marked because an
/// older frame may still be pending after the split's own frame was popped.
pub(super) fn undo_needed(program: &Program) -> Vec<bool> {
    let mut needed = vec![false; program.insns.len()];
    let mut work = Vec::new();
    let push = |pc: usize, needed: &mut [bool], work: &mut Vec<usize>| {
        if let Some(marked) = needed.get_mut(pc)
            && !*marked
        {
            *marked = true;
            work.push(pc);
        }
    };
    for (pc, insn) in program.insns.iter().enumerate() {
        match insn {
            Insn::Split(first, second) => {
                push(*first, &mut needed, &mut work);
                push(*second, &mut needed, &mut work);
            }
            Insn::Repeat {
                greedy, possessive, ..
            } if !*greedy || !*possessive => {
                push(pc + 1, &mut needed, &mut work);
            }
            _ => {}
        }
    }
    while let Some(pc) = work.pop() {
        for successor in successors(&program.insns[pc], pc).into_iter().flatten() {
            push(successor, &mut needed, &mut work);
        }
    }
    needed
}

fn successors(insn: &Insn, pc: usize) -> [Option<usize>; 2] {
    match *insn {
        Insn::Split(first, second) => [Some(first), Some(second)],
        Insn::Jump(target) => [Some(target), None],
        Insn::Match | Insn::Fail => [None, None],
        _ => [Some(pc + 1), None],
    }
}

/// A match attempt starts with no live captures. A split's alternate edge
/// carries its current state because the frame undoes all later writes;
/// fused repeat retries reach their successor with the same captures as
/// the first traversal. A bit represents either word of a capture.
pub(super) fn redundant_capture_clears(program: &Program) -> Vec<bool> {
    if !(1..=64).contains(&program.group_count)
        || !program
            .insns
            .iter()
            .any(|insn| matches!(insn, Insn::ClearCapture(_)))
    {
        return Vec::new();
    }
    let mut incoming = vec![None; program.insns.len()];
    let mut work = vec![0];
    incoming[0] = Some(0u64);
    let bit = |group: usize| 1u64 << (group - 1);
    while let Some(pc) = work.pop() {
        let mut current = incoming[pc].expect("reachable instruction");
        let insn = &program.insns[pc];
        match *insn {
            Insn::Save(slot) if (2..program.capture_slot_count()).contains(&slot) => {
                current |= bit(slot / 2);
            }
            Insn::ClearCapture(group) => current &= !bit(group as usize),
            _ => {}
        }
        for successor in successors(insn, pc).into_iter().flatten() {
            if let Some(previous) = incoming.get_mut(successor) {
                let merged = Some(previous.unwrap_or_default() | current);
                if *previous != merged {
                    *previous = merged;
                    work.push(successor);
                }
            }
        }
    }
    program
        .insns
        .iter()
        .zip(incoming)
        .map(|(insn, state)| {
            if let Insn::ClearCapture(group) = *insn {
                state.is_some_and(|state| state & bit(group as usize) == 0)
            } else {
                false
            }
        })
        .collect()
}
