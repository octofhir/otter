//! Lowering from the parsed AST to the executable [`Program`].
//!
//! Walks the [`crate::parser::ast::Node`] tree and emits the flat [`Insn`]
//! vector: capturing groups become `Save` pairs, alternation becomes
//! `Split`/`Jump` chains, and quantifiers desugar into split loops (unbounded)
//! or bounded optional chains (counted). Lookaround bodies are appended inline,
//! guarded by a `Jump` so ordinary control flow never enters them.
//!
//! # Contents
//! - [`lower`] — AST + capture metadata + flags → [`Program`].
//!
//! # Invariants
//! - Greedy quantifiers emit splits preferring the repeat branch; lazy
//!   quantifiers prefer the exit branch (§22.2.2 match priority).
//! - Counted repetition is bounded by the parser's `MAX_REPEAT`, so expansion
//!   cannot blow up the instruction vector.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-pattern-matching> (§22.2.2)

use crate::classes::{ClassSet, CodePointSet};
use crate::flags::Flags;
use crate::parser::Parsed;
use crate::parser::ast::{Assertion, GroupKind, Node, Quantifier};
use crate::program::{Insn, Program, RepeatAtom};

/// Lower a parsed pattern into an executable program.
pub(crate) fn lower(parsed: Parsed, flags: Flags) -> Program {
    // Loop-mark slots follow the capture slots in the shared slot vector.
    let mark_base = 2 * (parsed.group_count as usize + 1);
    let mut e = Emitter {
        insns: Vec::new(),
        classes: Vec::new(),
        next_mark: mark_base,
        backward: false,
    };
    // The overall-match bounds (slots 0/1) are not emitted as `Save`
    // instructions: the executor seeds slot 0 with the start offset before it
    // runs, and the terminating `Match` records slot 1. This removes two
    // instruction dispatches from every match.
    e.compile(&parsed.root);
    e.emit(Insn::Match);

    // Non-Unicode case-insensitive classes: close the class set under case
    // equivalence and clear the per-instruction `ignore_case` flag. A member
    // set holding every unit that canonicalizes like one of its members
    // matches exactly as §22.2.2.9 requires with a plain (case-sensitive)
    // test — which lets the executor take the fast ASCII-bitmap path instead
    // of a per-character case-fold probe. This is the hot path for `/i`
    // patterns such as `[a-z]{4,}` under the `i` flag.
    if !flags.is_unicode_mode() {
        let Emitter { insns, classes, .. } = &mut e;
        for insn in insns.iter_mut() {
            match insn {
                Insn::Class {
                    class, ignore_case, ..
                } if *ignore_case => {
                    classes[*class as usize].fold_canonical_case();
                    *ignore_case = false;
                }
                Insn::Repeat {
                    atom:
                        RepeatAtom::Class {
                            class, ignore_case, ..
                        },
                    ..
                } if *ignore_case => {
                    classes[*class as usize].fold_canonical_case();
                    *ignore_case = false;
                }
                _ => {}
            }
        }
    } else {
        // Unicode case-insensitive classes: bake the full simple-case
        // closure into the member set (so `[K]` also matches the Kelvin
        // sign, `[k]` matches it too, etc.) and drop the per-character
        // probe — which only folds the subject, not the class members.
        // Very large classes (`\p{L}`, near-total ranges) keep the
        // match-time probe: expanding their closure is costly and they
        // already contain almost all of it.
        const UNICODE_FOLD_CLASS_LIMIT: u32 = 1024;
        let Emitter { insns, classes, .. } = &mut e;
        for insn in insns.iter_mut() {
            let (class, ignore_case) = match insn {
                Insn::Class {
                    class, ignore_case, ..
                } => (class, ignore_case),
                Insn::Repeat {
                    atom:
                        RepeatAtom::Class {
                            class, ignore_case, ..
                        },
                    ..
                } => (class, ignore_case),
                _ => continue,
            };
            if *ignore_case
                && classes[*class as usize].code_point_count() <= UNICODE_FOLD_CLASS_LIMIT
            {
                classes[*class as usize].fold_unicode_case();
                *ignore_case = false;
            }
        }
    }

    // Precompute each class's ASCII membership bitmap so the executor tests the
    // dominant ASCII range with one bit check instead of a binary search.
    for set in &mut e.classes {
        set.finalize_ascii();
    }

    // Auto-possessify greedy fused repeats whose give-back is provably futile.
    mark_possessive(&mut e.insns, &e.classes, flags.is_unicode_mode());
    let lead_possessive_run = lead_possessive_run(&e.insns);
    let start_anchored = start_anchored(&e.insns);
    let unicode = flags.is_unicode_mode();
    let required_literal = crate::program::RequiredLiteral::for_complete_program(
        &e.insns,
        unicode,
        parsed.group_count,
    )
    .or_else(|| {
        (!start_anchored)
            .then(|| compute_required_literal(&e.insns, &e.classes, unicode))
            .flatten()
            .map(|(units, min_offset, max_offset)| {
                crate::program::RequiredLiteral::new(units, min_offset, max_offset)
            })
    });

    let follows = if unicode {
        Vec::new()
    } else {
        mark_follows(&mut e.insns, &e.classes, flags.ignore_case)
    };

    let loop_marks = e.next_mark - mark_base;
    let prefilter =
        compute_first_set(&e.insns, &e.classes, flags.ignore_case, unicode).map(|(set, canon)| {
            if canon {
                crate::program::Prefilter::from_set_canon(&set, unicode)
            } else {
                crate::program::Prefilter::from_set(&set)
            }
        });
    let names: std::sync::Arc<[String]> = parsed
        .group_names
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect();
    Program {
        insns: e.insns,
        classes: e.classes,
        follows,
        group_count: parsed.group_count,
        names,
        unicode,
        loop_marks,
        prefilter,
        lead_possessive_run,
        start_anchored,
        required_literal,
    }
}

/// Instructions the literal-prefix walk may visit before giving up, so a `Jump`
/// cycle or a wide alternation cannot make the analysis quadratic.
const LITERAL_WALK_BUDGET: u32 = 512;

/// How deep alternation nesting may go before the literal-prefix walk stops
/// descending.
const LITERAL_MAX_DEPTH: u32 = 24;

/// The literal run every match must contain and the window of distances from
/// the match start it sits at — see [`Program::required_literal`].
///
/// Two analyses offer one: the literal every match begins with (window `0..=0`)
/// and the longest literal instruction every match passes through a bounded
/// distance in. The longer run filters better, so it wins; the prefix wins a
/// tie, since its window admits a single start per occurrence.
fn compute_required_literal(
    insns: &[Insn],
    classes: &[ClassSet],
    unicode: bool,
) -> Option<(Vec<u16>, usize, usize)> {
    let prefix = compute_literal_prefix(insns);
    let inner = inner_literal(insns, classes, unicode);
    match (prefix, inner) {
        (Some(prefix), Some(inner)) if inner.0.len() > prefix.len() => Some(inner),
        (Some(prefix), _) => Some((prefix, 0, 0)),
        (None, inner) => inner,
    }
}

/// Largest program the offset analysis models; a larger one keeps only its
/// literal prefix.
const OFFSET_ANALYSIS_LIMIT: usize = 4096;

/// Widest distance from the match start the offset analysis tracks; anything
/// farther counts as unbounded.
const MAX_LITERAL_OFFSET: usize = 1024;

/// How many times an instruction's offset window may change before it is
/// treated as unbounded — a window still changing sits on a consuming loop.
const OFFSET_WIDENING_ROUNDS: u8 = 4;

/// The longest `CharSeq` every match passes through, with the fewest and most
/// code units any match consumes before reaching it.
///
/// A forward pass over the main region (lookaround bodies are entered only
/// through their assertion and consume nothing on the outer path) gives every
/// instruction the window of distances from the match start it can be reached
/// at; a loop or an unbounded atom on the way makes the window unbounded. A
/// candidate is required when `Match` is unreachable once it is removed.
fn inner_literal(
    insns: &[Insn],
    classes: &[ClassSet],
    unicode: bool,
) -> Option<(Vec<u16>, usize, usize)> {
    let n = insns.len();
    if n == 0 || n > OFFSET_ANALYSIS_LIMIT {
        return None;
    }
    // `(fewest, most)` units consumed before an instruction runs; `None` as
    // the most means unbounded.
    let mut window: Vec<Option<(usize, Option<usize>)>> = vec![None; n];
    let mut changes = vec![0u8; n];
    window[0] = Some((0, Some(0)));
    let mut work = vec![0usize];
    while let Some(pc) = work.pop() {
        let Some((lo, hi)) = window[pc] else {
            continue;
        };
        let (width_lo, width_hi) = insn_width(&insns[pc], classes, unicode);
        let out_lo = lo.saturating_add(width_lo);
        let out_hi = hi
            .zip(width_hi)
            .map(|(a, b)| a.saturating_add(b))
            .filter(|&most| most <= MAX_LITERAL_OFFSET);
        for next in main_successors(insns, pc).into_iter().flatten() {
            if next >= n {
                continue;
            }
            let mut merged = match window[next] {
                None => (out_lo, out_hi),
                Some((l, h)) => (l.min(out_lo), h.zip(out_hi).map(|(a, b)| a.max(b))),
            };
            if window[next] == Some(merged) {
                continue;
            }
            changes[next] = changes[next].saturating_add(1);
            if changes[next] > OFFSET_WIDENING_ROUNDS {
                merged.1 = None;
            }
            window[next] = Some(merged);
            work.push(next);
        }
    }
    let mut candidates: Vec<(usize, usize, usize)> = (0..n)
        .filter_map(|pc| match (&insns[pc], window[pc]) {
            (Insn::CharSeq(_), Some((lo, Some(hi)))) => Some((pc, lo, hi)),
            _ => None,
        })
        .collect();
    // Longest run first; among equals, the narrowest window, then the
    // nearest one.
    candidates.sort_by_key(|&(pc, lo, hi)| {
        let len = match &insns[pc] {
            Insn::CharSeq(seq) => seq.len(),
            _ => 0,
        };
        (core::cmp::Reverse(len), hi - lo, hi)
    });
    candidates
        .into_iter()
        .find(|&(pc, _, _)| !match_reachable_without(insns, pc))
        .and_then(|(pc, lo, hi)| match &insns[pc] {
            Insn::CharSeq(seq) => Some((seq.to_vec(), lo, hi)),
            _ => None,
        })
}

/// The instructions control can reach next from `pc` on the outer path.
fn main_successors(insns: &[Insn], pc: usize) -> [Option<usize>; 2] {
    match &insns[pc] {
        Insn::Match | Insn::LookMatch | Insn::Fail => [None, None],
        Insn::Jump(t) => [Some(*t), None],
        Insn::Split(a, b) => [Some(*a), Some(*b)],
        _ => [Some(pc + 1), None],
    }
}

/// Whether some path from entry reaches `Match` without running `skip`.
fn match_reachable_without(insns: &[Insn], skip: usize) -> bool {
    let mut visited = vec![false; insns.len()];
    let mut work = vec![0usize];
    while let Some(pc) = work.pop() {
        if pc >= insns.len() || pc == skip || visited[pc] {
            continue;
        }
        visited[pc] = true;
        if matches!(insns[pc], Insn::Match) {
            return true;
        }
        work.extend(main_successors(insns, pc).into_iter().flatten());
    }
    false
}

/// The fewest and most code units one instruction consumes; `None` as the most
/// means unbounded. A code point is one unit outside `u`/`v` and one or two
/// within it.
fn insn_width(insn: &Insn, classes: &[ClassSet], unicode: bool) -> (usize, Option<usize>) {
    let code_point = (1, Some(if unicode { 2 } else { 1 }));
    match insn {
        Insn::Char { cp, .. } if *cp > 0xFFFF => (2, Some(2)),
        Insn::Char { .. } | Insn::AnyChar { .. } => code_point,
        Insn::CharSeq(seq) => (seq.len(), Some(seq.len())),
        Insn::Class { class, .. } if classes[*class as usize].strings.is_empty() => code_point,
        // A class with string alternatives can consume a whole sequence.
        Insn::Class { .. } | Insn::BackRef { .. } => (0, None),
        Insn::Repeat { min, .. } => (*min as usize, None),
        Insn::Match
        | Insn::LookMatch
        | Insn::Fail
        | Insn::Jump(_)
        | Insn::Split(..)
        | Insn::Save(_)
        | Insn::ClearCapture(_)
        | Insn::SetMark(_)
        | Insn::CheckProgress(_)
        | Insn::AssertStart { .. }
        | Insn::AssertEnd { .. }
        | Insn::WordBoundary { .. }
        | Insn::Look { .. } => (0, Some(0)),
    }
}

/// The literal code units every match must begin with, when there are at least
/// two.
///
/// Walks the paths leaving entry and returns their longest common literal
/// prefix, so an alternation of literals that share a head (`ab|ac`) still
/// yields `ab`'s and `ac`'s shared `a`… and a plain literal pattern yields all
/// of it. Case-insensitive atoms contribute nothing: the scan compares units
/// verbatim, and folding belongs to the first-set prefilter instead.
fn compute_literal_prefix(insns: &[Insn]) -> Option<Vec<u16>> {
    let mut budget = LITERAL_WALK_BUDGET;
    let units = path_literal(insns, 0, &mut budget, 0);
    (units.len() >= 2).then_some(units)
}

/// The literal units a single path from `pc` must consume before it reaches
/// something the scan cannot characterize. An alternation contributes the
/// common prefix of its two arms.
fn path_literal(insns: &[Insn], mut pc: usize, budget: &mut u32, depth: u32) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::new();
    loop {
        if *budget == 0 {
            return out;
        }
        *budget -= 1;
        match insns.get(pc) {
            // Zero-width bookkeeping and assertions move nothing, so whatever
            // literal follows still sits at the match's start position.
            Some(
                Insn::Save(_)
                | Insn::ClearCapture(_)
                | Insn::SetMark(_)
                | Insn::CheckProgress(_)
                | Insn::AssertStart { .. }
                | Insn::AssertEnd { .. }
                | Insn::WordBoundary { .. },
            ) => pc += 1,
            Some(Insn::Jump(t)) => pc = *t,
            Some(Insn::Char {
                cp,
                ignore_case: false,
            }) if *cp < 0x1_0000 && !(0xD800..=0xDFFF).contains(cp) => {
                out.push(*cp as u16);
                pc += 1;
            }
            Some(Insn::CharSeq(seq)) => {
                out.extend_from_slice(seq);
                pc += 1;
            }
            Some(Insn::Split(a, b)) if depth < LITERAL_MAX_DEPTH => {
                let left = path_literal(insns, *a, budget, depth + 1);
                let right = path_literal(insns, *b, budget, depth + 1);
                let shared = left
                    .iter()
                    .zip(right.iter())
                    .take_while(|(x, y)| x == y)
                    .count();
                out.extend_from_slice(&left[..shared]);
                return out;
            }
            // Anything else consumes unpredictably (a class, `.`, a repeat, a
            // backreference) or leaves the straight-line prefix (a lookaround,
            // the pattern end).
            _ => return out,
        }
    }
}

/// Whether every path from entry asserts start-of-input before consuming
/// anything — see [`Program::start_anchored`].
///
/// Walks the zero-width prefix of every path. A path is anchored once it
/// reaches a non-multiline `^`, since nothing before that point moved the
/// position; reaching anything that consumes, branches into a lookaround, or
/// asserts `^` *with* multiline (where `^` also holds after a line terminator)
/// leaves the pattern unanchored. Other zero-width assertions are passed
/// through: they neither move the position nor pin it.
fn start_anchored(insns: &[Insn]) -> bool {
    let mut visited = vec![false; insns.len()];
    let mut work = vec![0usize];
    let mut anchored_any = false;
    while let Some(pc) = work.pop() {
        if pc >= insns.len() || visited[pc] {
            continue;
        }
        visited[pc] = true;
        match &insns[pc] {
            Insn::AssertStart { multiline: false } => anchored_any = true,
            Insn::Save(_) | Insn::ClearCapture(_) | Insn::SetMark(_) | Insn::CheckProgress(_) => {
                work.push(pc + 1);
            }
            Insn::AssertEnd { .. } | Insn::WordBoundary { .. } => work.push(pc + 1),
            Insn::Jump(t) => work.push(*t),
            Insn::Split(a, b) => {
                work.push(*a);
                work.push(*b);
            }
            _ => return false,
        }
    }
    anchored_any
}

/// Whether the unique first consuming instruction — reached from entry through
/// only zero-width bookkeeping and unconditional jumps — is a possessive greedy
/// repeat with `min >= 1`. See [`Program::lead_possessive_run`]. A branch,
/// assertion, or any other first consumer makes the whole-run skip unsound, so
/// the walk bails (returns `false`) on anything else.
fn lead_possessive_run(insns: &[Insn]) -> bool {
    let mut pc = 0;
    for _ in 0..=insns.len() {
        match insns.get(pc) {
            Some(
                Insn::Save(_) | Insn::ClearCapture(_) | Insn::SetMark(_) | Insn::CheckProgress(_),
            ) => {
                pc += 1;
            }
            Some(Insn::Jump(t)) => pc = *t,
            Some(Insn::Repeat {
                greedy: true,
                possessive: true,
                min,
                ..
            }) if *min >= 1 => return true,
            _ => return false,
        }
    }
    false
}

/// If every match must begin by consuming a single literal or non-negated class
/// — including a leading alternation of such (`foo|bar`) or a leading quantified
/// atom whose start is still characterizable — return the code points that can
/// start a match plus whether the scan must canonicalize the input first.
///
/// The boolean is `true` when any leading atom matches case-insensitively
/// (`i` flag, or an inline `(?i:` modifier); in that case the returned set holds
/// the *canonicalized* member code points so the scan can fold each input code
/// point and compare, mirroring `char_eq` exactly. `None` for any
/// non-characterizable leading instruction (anchor, `.`, backref, lookaround, or
/// a path that can match the empty string), or a leading class too large for
/// canonicalization to pay off.
fn compute_first_set(
    insns: &[Insn],
    classes: &[crate::classes::ClassSet],
    ignore_case: bool,
    unicode: bool,
) -> Option<(CodePointSet, bool)> {
    first_set_from(insns, classes, ignore_case, unicode, 0)
}

/// [`compute_first_set`] of the program run from instruction `entry`.
fn first_set_from(
    insns: &[Insn],
    classes: &[crate::classes::ClassSet],
    ignore_case: bool,
    unicode: bool,
    entry: usize,
) -> Option<(CodePointSet, bool)> {
    // BFS over the zero-width-passable prefix: follow control flow until the
    // first consuming instruction on every path. Every reachable consuming
    // instruction must be a literal or non-negated class, or the whole filter
    // is unsound (could skip a valid start) and we bail.
    let mut out = CodePointSet::new();
    let mut needs_canon = ignore_case;
    let mut visited = vec![false; insns.len()];
    let mut work = vec![entry];
    while let Some(pc) = work.pop() {
        if pc >= insns.len() || visited[pc] {
            continue;
        }
        visited[pc] = true;
        match &insns[pc] {
            // Zero-width control flow / bookkeeping: pass through.
            Insn::Save(_) | Insn::ClearCapture(_) | Insn::SetMark(_) | Insn::CheckProgress(_) => {
                work.push(pc + 1)
            }
            // Leading zero-width assertions (`^`, `$`, `\b`/`\B`) consume nothing,
            // so the first *consumed* code point still comes from whatever follows
            // them. Pass through to characterize it — the prefilter then skips
            // positions whose code point cannot begin the match (e.g. the
            // non-letters in `\b[a-z]{4,}\b`), and the assertion itself is
            // re-checked by the matcher at each surviving candidate. Reaching
            // `Match` through here still yields no prefilter (handled below),
            // so an empty-matchable prefix stays unfiltered.
            Insn::AssertStart { .. } | Insn::AssertEnd { .. } | Insn::WordBoundary { .. } => {
                work.push(pc + 1)
            }
            Insn::Jump(t) => work.push(*t),
            Insn::Split(a, b) => {
                work.push(*a);
                work.push(*b);
            }
            // First consuming instruction on this path: must be characterizable.
            // A case-insensitive atom forces canonicalization of the whole set.
            Insn::Char { cp, ignore_case } => {
                needs_canon |= *ignore_case;
                out.insert(*cp);
            }
            // A fused literal run starts with its first unit.
            Insn::CharSeq(seq) => out.insert(u32::from(seq[0])),
            Insn::Class {
                class,
                negate,
                ignore_case,
            } if classes[*class as usize].strings.is_empty() => {
                needs_canon |= *ignore_case;
                // A negated class can begin a match with anything outside the
                // set, so its start set is the complement — letting the scan
                // skip exactly the excluded characters (e.g. the separators of
                // `[^,\n]+`). If the pattern is case-insensitive the resulting
                // complement is too large to canonicalize and the filter is
                // dropped upstream.
                let cps = &classes[*class as usize].code_points;
                if *negate {
                    out.union_with(&cps.negate());
                } else {
                    out.union_with(cps);
                }
            }
            // A fused repeat's atom is the first thing matched. Contribute its
            // start set; if it may match zero times (`min == 0`), also follow
            // through to whatever can begin after it.
            Insn::Repeat { atom, min, .. } => {
                use crate::program::RepeatAtom;
                match atom {
                    RepeatAtom::Char { cp, ignore_case } => {
                        needs_canon |= *ignore_case;
                        out.insert(*cp);
                    }
                    RepeatAtom::Class {
                        class,
                        negate,
                        ignore_case,
                    } if classes[*class as usize].strings.is_empty() => {
                        needs_canon |= *ignore_case;
                        let cps = &classes[*class as usize].code_points;
                        if *negate {
                            out.union_with(&cps.negate());
                        } else {
                            out.union_with(cps);
                        }
                    }
                    // A full class still requires a unit when min > 0. Keep
                    // the filter that skips an attempt at the subject end.
                    RepeatAtom::Any { dot_all: true } => out = CodePointSet::new().negate(),
                    _ => return None,
                }
                if *min == 0 {
                    work.push(pc + 1);
                }
            }
            // Anything else (anchor, `.`, backref, lookaround, negated/string
            // class, or `Match` reachable zero-width) makes the start set
            // unsound.
            _ => return None,
        }
    }
    if out.is_empty() {
        return None;
    }
    if needs_canon {
        out = canonicalize_set(&out, unicode)?;
        if out.is_empty() {
            return None;
        }
    }
    Some((out, needs_canon))
}

/// Fold every member of `set` to its canonical form (`fold_unicode` under `u`/
/// `v`, else `canonicalize`). Returns `None` when the set is too large for the
/// per-code-point fold to be worth it — such a prefilter would barely filter.
fn canonicalize_set(set: &CodePointSet, unicode: bool) -> Option<CodePointSet> {
    const MAX_FOLD: u32 = 4096;
    let mut count: u32 = 0;
    for r in set.ranges() {
        count = count.saturating_add(*r.end() - *r.start() + 1);
        if count > MAX_FOLD {
            return None;
        }
    }
    let mut out = CodePointSet::new();
    for r in set.ranges() {
        for cp in *r.start()..=*r.end() {
            let c = if unicode {
                crate::casefold::fold_unicode(cp)
            } else {
                crate::casefold::canonicalize(cp)
            };
            out.insert(c);
        }
    }
    Some(out)
}

/// Attach to every fused [`Insn::Repeat`] that schedules other lengths the
/// set of code units that can begin its continuation, and return those sets.
///
/// The continuation is characterized exactly as a match start is
/// ([`first_set_from`]): every path from it must consume a literal or class
/// before it can accept, so a length whose next unit is outside the set (or
/// that leaves no unit) fails before any effect, and skipping it changes
/// neither the language nor a capture. A set admitting every low unit filters
/// nothing and is not attached.
fn mark_follows(insns: &mut [Insn], classes: &[ClassSet], ignore_case: bool) -> Vec<[u8; 256]> {
    let mut follows: Vec<[u8; 256]> = Vec::new();
    for pc in 0..insns.len() {
        if !matches!(
            insns[pc],
            Insn::Repeat {
                possessive: false,
                ..
            }
        ) {
            continue;
        }
        let Some((set, canon)) = first_set_from(insns, classes, ignore_case, false, pc + 1) else {
            continue;
        };
        let prefilter = if canon {
            crate::program::Prefilter::from_set_canon(&set, false)
        } else {
            crate::program::Prefilter::from_set(&set)
        };
        let table = prefilter.latin1_table();
        if table.iter().all(|&member| member != 0) {
            continue;
        }
        let index = match follows.iter().position(|known| *known == table) {
            Some(index) => index,
            None => {
                follows.push(table);
                follows.len() - 1
            }
        };
        if let Insn::Repeat { follow, .. } = &mut insns[pc] {
            *follow = u32::try_from(index).ok();
        }
    }
    follows
}

/// Mark every greedy fused [`Insn::Repeat`] whose give-back is provably futile
/// as possessive — see the field doc on [`Insn::Repeat`] and §4 of
/// `REGEX_RESEARCH.md` for the soundness argument (PCRE2 auto-possessification).
///
/// A greedy `C+`/`C*` is possessifiable when the unique required atom `A` that
/// must follow it (reached through only zero-width bookkeeping and unconditional
/// jumps — no alternation, assertion, lookaround, or end-of-pattern) matches a
/// set of code points disjoint from `C`'s. Then no give-back position (which is
/// always inside the consumed `C`-run) can ever satisfy `A`, so dropping the
/// give-back changes neither the accepted language nor any capture.
fn mark_possessive(insns: &mut [Insn], classes: &[ClassSet], unicode: bool) {
    // Cap on how many distinct code points a repeat atom may match before the
    // disjointness test is skipped. A huge set (e.g. a negated class) is left
    // non-possessive rather than enumerated.
    const REP_CAP: usize = 2048;
    let mut marks: Vec<usize> = Vec::new();
    for (i, insn) in insns.iter().enumerate() {
        if let Insn::Repeat {
            atom,
            greedy: true,
            possessive: false,
            ..
        } = insn
        {
            let Some(rep) = repeat_atom_set(atom, classes) else {
                continue;
            };
            let Some(chars) = bounded_members(&rep, REP_CAP) else {
                continue;
            };
            let Some(fpc) = follower_pc(insns, i + 1) else {
                continue;
            };
            // Disjoint — and so possessifiable — iff no character the repeat can
            // consume can also match the required follower atom. The membership
            // test mirrors the executor's `char_eq`/`class_member` exactly, so
            // case folding (the `/i` follower atom keeps its `ignore_case` flag)
            // is handled with no language drift.
            if chars
                .iter()
                .all(|&c| !follower_matches(&insns[fpc], classes, c, unicode))
            {
                marks.push(i);
            }
        }
    }
    for i in marks {
        if let Insn::Repeat { possessive, .. } = &mut insns[i] {
            *possessive = true;
        }
    }
}

/// The exact code points a fused-repeat atom can consume, or `None` when the set
/// cannot be characterized here without reconstructing a case-fold orbit
/// (`.`/`AnyChar`, or a case-insensitive atom). Non-Unicode `/i` classes have
/// already been folded into the set with `ignore_case` cleared, so the common
/// `/i` class repeat is still characterized.
fn repeat_atom_set(atom: &RepeatAtom, classes: &[ClassSet]) -> Option<CodePointSet> {
    match atom {
        RepeatAtom::Char {
            cp,
            ignore_case: false,
        } => {
            let mut s = CodePointSet::new();
            s.insert(*cp);
            Some(s)
        }
        RepeatAtom::Class {
            class,
            negate,
            ignore_case: false,
        } => {
            let cps = &classes[*class as usize].code_points;
            Some(if *negate { cps.negate() } else { cps.clone() })
        }
        RepeatAtom::Char { .. } | RepeatAtom::Class { .. } | RepeatAtom::Any { .. } => None,
    }
}

/// Expand `set` to its individual code points, or `None` when it has more than
/// `cap` members (too large to enumerate cheaply for the disjointness test).
fn bounded_members(set: &CodePointSet, cap: usize) -> Option<Vec<u32>> {
    let mut total: usize = 0;
    for r in set.ranges() {
        total = total.saturating_add((*r.end() - *r.start()) as usize + 1);
        if total > cap {
            return None;
        }
    }
    let mut out = Vec::with_capacity(total);
    for r in set.ranges() {
        out.extend(*r.start()..=*r.end());
    }
    Some(out)
}

/// Walk forward from `start` through zero-width bookkeeping instructions and
/// unconditional jumps to the first *consuming* instruction, returning its
/// index. Returns `None` — disabling possessification — for any control flow
/// that could make a give-back necessary: a branch (`Split`), an assertion, a
/// lookaround, a backreference, a repeat that may match zero times, or reaching
/// the pattern end. The iteration count is bounded by the program length so a
/// `Jump` cycle cannot loop forever.
fn follower_pc(insns: &[Insn], start: usize) -> Option<usize> {
    let mut pc = start;
    for _ in 0..=insns.len() {
        match insns.get(pc)? {
            Insn::Save(_) | Insn::ClearCapture(_) | Insn::SetMark(_) | Insn::CheckProgress(_) => {
                pc += 1;
            }
            Insn::Jump(t) => pc = *t,
            Insn::Char { .. } | Insn::CharSeq(_) | Insn::Class { .. } | Insn::AnyChar { .. } => {
                return Some(pc);
            }
            // A `min == 0` repeat could be skipped, handing an interior run
            // position to whatever follows — too complex to characterize, bail.
            Insn::Repeat { min, .. } if *min >= 1 => return Some(pc),
            _ => return None,
        }
    }
    None
}

/// Whether the consuming instruction at `insn` can match code point `c`. Mirrors
/// the executor's matching predicate (including `/i` folding) so the disjointness
/// analysis never disagrees with execution. Only called on the consuming
/// instructions [`follower_pc`] returns.
fn follower_matches(insn: &Insn, classes: &[ClassSet], c: u32, unicode: bool) -> bool {
    match insn {
        Insn::Char { cp, ignore_case } => char_matches(*cp, c, *ignore_case, unicode),
        Insn::CharSeq(seq) => c == u32::from(seq[0]),
        Insn::Class {
            class,
            negate,
            ignore_case,
        } => class_matches(&classes[*class as usize], *negate, c, *ignore_case, unicode),
        Insn::AnyChar { dot_all } => *dot_all || !is_line_terminator(c),
        Insn::Repeat { atom, .. } => match atom {
            RepeatAtom::Char { cp, ignore_case } => char_matches(*cp, c, *ignore_case, unicode),
            RepeatAtom::Class {
                class,
                negate,
                ignore_case,
            } => class_matches(&classes[*class as usize], *negate, c, *ignore_case, unicode),
            RepeatAtom::Any { dot_all } => *dot_all || !is_line_terminator(c),
        },
        // follower_pc never returns any other instruction.
        _ => true,
    }
}

fn fold(cp: u32, unicode: bool) -> u32 {
    if unicode {
        crate::casefold::fold_unicode(cp)
    } else {
        crate::casefold::canonicalize(cp)
    }
}

fn char_matches(target: u32, c: u32, ignore_case: bool, unicode: bool) -> bool {
    c == target || (ignore_case && fold(c, unicode) == fold(target, unicode))
}

fn class_matches(set: &ClassSet, negate: bool, c: u32, ignore_case: bool, unicode: bool) -> bool {
    let mut inside = set.code_points.contains(c);
    if !inside && ignore_case {
        inside = set
            .code_points
            .contains(crate::casefold::ascii_other_case(c));
        if !inside && unicode {
            inside = set.code_points.contains(crate::casefold::fold_unicode(c));
        }
    }
    inside != negate
}

fn is_line_terminator(cp: u32) -> bool {
    matches!(cp, 0x0A | 0x0D | 0x2028 | 0x2029)
}

struct Emitter {
    insns: Vec<Insn>,
    /// Out-of-line class sets; an `Insn::Class` stores an index into this.
    classes: Vec<ClassSet>,
    /// Next free loop-mark slot.
    next_mark: usize,
    /// `true` while lowering the body of a lookbehind. §22.2.2.4 evaluates such
    /// a body with direction -1: concatenations run right to left and every
    /// atom consumes the input *before* the current position. Emission mirrors
    /// that by reversing sequence order; the executor moves the position
    /// backwards for the whole region.
    backward: bool,
}

impl Emitter {
    fn emit(&mut self, insn: Insn) -> usize {
        let at = self.insns.len();
        self.insns.push(insn);
        at
    }

    /// Emit a pending literal run: nothing for an empty run, a single `Char` for
    /// one unit, a fused `CharSeq` for two or more. Clears the run.
    fn flush_char_run(&mut self, run: &mut Vec<u16>) {
        // A backward concatenation collected the run in reverse; the fused
        // instruction still compares a forward slice of the subject, so restore
        // source order before emitting it.
        if self.backward {
            run.reverse();
        }
        match run.len() {
            0 => {}
            1 => {
                self.emit(Insn::Char {
                    cp: u32::from(run[0]),
                    ignore_case: false,
                });
            }
            _ => {
                self.emit(Insn::CharSeq(run.as_slice().into()));
            }
        }
        run.clear();
    }

    /// Store a class set out of line, returning its index for an `Insn::Class`.
    fn intern_class(&mut self, set: ClassSet) -> u32 {
        let idx = self.classes.len() as u32;
        self.classes.push(set);
        idx
    }

    fn here(&self) -> usize {
        self.insns.len()
    }

    fn new_mark(&mut self) -> usize {
        let m = self.next_mark;
        self.next_mark += 1;
        m
    }

    fn compile(&mut self, node: &Node) {
        match node {
            Node::Empty => {}
            Node::Char { cp, ignore_case } => {
                self.emit(Insn::Char {
                    cp: *cp,
                    ignore_case: *ignore_case,
                });
            }
            Node::AnyChar { dot_all } => {
                self.emit(Insn::AnyChar { dot_all: *dot_all });
            }
            Node::Class {
                set,
                negate,
                ignore_case,
            } => {
                if set.strings.is_empty() {
                    let class = self.intern_class(set.clone());
                    self.emit(Insn::Class {
                        class,
                        negate: *negate,
                        ignore_case: *ignore_case,
                    });
                } else {
                    // A `v`-mode class with string alternatives matches a
                    // variable-length input, so lower it as an alternation
                    // `(?: s1 | s2 | … | [codePoints] )`. Longer strings are
                    // tried first (§22.2.2 match priority); the parser has
                    // already rejected a negated string-bearing class.
                    let mut strings = set.strings.clone();
                    strings.sort_by_key(|s| std::cmp::Reverse(s.len()));
                    let mut alts: Vec<Node> = Vec::with_capacity(strings.len() + 1);
                    for s in strings {
                        let seq: Vec<Node> = s
                            .iter()
                            .map(|cp| Node::Char {
                                cp: *cp,
                                ignore_case: *ignore_case,
                            })
                            .collect();
                        alts.push(if seq.is_empty() {
                            Node::Empty
                        } else {
                            Node::Concat(seq)
                        });
                    }
                    if !set.code_points.is_empty() {
                        alts.push(Node::Class {
                            set: crate::classes::ClassSet::from_code_points(
                                set.code_points.clone(),
                            ),
                            negate: false,
                            ignore_case: *ignore_case,
                        });
                    }
                    self.compile_alternation(&alts);
                }
            }
            Node::Assert(a) => {
                let insn = match a {
                    Assertion::StartOfLine { multiline } => Insn::AssertStart {
                        multiline: *multiline,
                    },
                    Assertion::EndOfLine { multiline } => Insn::AssertEnd {
                        multiline: *multiline,
                    },
                    Assertion::WordBoundary {
                        invert,
                        ignore_case,
                    } => Insn::WordBoundary {
                        invert: *invert,
                        ignore_case: *ignore_case,
                    },
                };
                self.emit(insn);
            }
            Node::BackRef {
                indices,
                ignore_case,
            } => {
                self.emit(Insn::BackRef {
                    indices: indices.clone().into_boxed_slice(),
                    ignore_case: *ignore_case,
                });
            }
            Node::Concat(nodes) => {
                // A concatenation containing a node that can never match can
                // never match either, so the whole sequence lowers to one
                // `Fail` rather than instructions no subject can reach.
                if nodes.iter().any(never_matches) {
                    self.emit(Insn::Fail);
                    return;
                }
                // Fuse a run of consecutive case-sensitive BMP literals into one
                // `CharSeq` so the matcher confirms them in a single slice
                // comparison rather than one dispatch per character. A
                // quantified literal is a `Repeat`/`Split` node, not a bare
                // `Char`, so only genuine fixed runs collect here.
                let mut run: Vec<u16> = Vec::new();
                let ordered: Vec<&Node> = if self.backward {
                    nodes.iter().rev().collect()
                } else {
                    nodes.iter().collect()
                };
                for n in ordered {
                    if let Node::Char {
                        cp,
                        ignore_case: false,
                    } = n
                        && *cp < 0x1_0000
                        && !(0xD800..=0xDFFF).contains(cp)
                    {
                        run.push(*cp as u16);
                        continue;
                    }
                    self.flush_char_run(&mut run);
                    self.compile(n);
                }
                self.flush_char_run(&mut run);
            }
            Node::Alternate(alts) => self.compile_alternation(alts),
            Node::Repeat { node, quant } => self.compile_repeat(node, *quant),
            Node::Group { kind, body } => self.compile_group(kind, body),
        }
    }

    fn compile_alternation(&mut self, alts: &[Node]) {
        // Alternatives that can never match contribute no reachable path, so
        // dropping them removes both their instructions and their influence on
        // the start-set analyses. Group numbering is fixed by the parser and is
        // unaffected: a dropped alternative's groups simply stay unset, exactly
        // as they would have.
        let live: Vec<&Node> = alts.iter().filter(|n| !never_matches(n)).collect();
        let alts: &[&Node] = &live;
        if alts.is_empty() {
            self.emit(Insn::Fail);
            return;
        }
        if alts.len() == 1 {
            self.compile(alts[0]);
            return;
        }
        let mut exit_jumps = Vec::new();
        for (i, alt) in alts.iter().enumerate() {
            if i + 1 < alts.len() {
                let split = self.emit(Insn::Split(0, 0));
                let a_start = self.here();
                self.compile(alt);
                exit_jumps.push(self.emit(Insn::Jump(0)));
                let b_start = self.here();
                self.insns[split] = Insn::Split(a_start, b_start);
            } else {
                self.compile(alt);
            }
        }
        let end = self.here();
        for j in exit_jumps {
            self.insns[j] = Insn::Jump(end);
        }
    }

    fn compile_repeat(&mut self, node: &Node, quant: Quantifier) {
        let Quantifier { min, max, greedy } = quant;
        // §22.2.1 puts no ceiling on a counted quantifier's DecimalDigits, and
        // the parser saturates anything wider than the bound width. A saturated
        // maximum is unreachable for any subject, so it lowers as unbounded; a
        // saturated minimum demands more input than a subject can hold whenever
        // the body always consumes, so the repeat can never match at all.
        let max = max.filter(|max| *max <= crate::parser::MAX_REPEAT);
        if min > crate::parser::MAX_REPEAT && consumes_input(node) {
            self.emit(Insn::Fail);
            return;
        }
        let min = min.min(crate::parser::MAX_REPEAT);
        // Fuse an unbounded repeat of a single atom into one instruction so the
        // matcher consumes it in a tight loop instead of dispatching a split per
        // repetition. The executor scans code units directly outside `u`/`v` and
        // decodes code points under it, so both modes fuse.
        if max.is_none()
            && let Some(atom) = self.fuseable_atom(node)
        {
            self.emit(Insn::Repeat {
                atom,
                min,
                greedy,
                possessive: false,
                follow: None,
            });
            return;
        }
        let captures = capture_indices(node);
        for _ in 0..min {
            self.clear_captures(&captures);
            self.compile(node);
        }
        match max {
            None => self.compile_star(node, greedy, &captures),
            Some(max) => self.compile_bounded(node, max - min, greedy, &captures),
        }
    }

    /// The fused-repeat atom for `node`, when it is a single atom (a literal,
    /// `.`, or a string-free class). Interns the class set if any.
    fn fuseable_atom(&mut self, node: &Node) -> Option<crate::program::RepeatAtom> {
        use crate::program::RepeatAtom;
        match node {
            Node::Char { cp, ignore_case } => Some(RepeatAtom::Char {
                cp: *cp,
                ignore_case: *ignore_case,
            }),
            Node::AnyChar { dot_all } => Some(RepeatAtom::Any { dot_all: *dot_all }),
            Node::Class {
                set,
                negate,
                ignore_case,
            } if set.strings.is_empty() => {
                // Both [\s\S] and [^] match every code point, including
                // line terminators and lone surrogates, under any case mode.
                let matches_all = if *negate {
                    set.code_points.is_empty()
                } else {
                    set.code_points.is_full()
                };
                if matches_all {
                    return Some(RepeatAtom::Any { dot_all: true });
                }
                let class = self.intern_class(set.clone());
                Some(RepeatAtom::Class {
                    class,
                    negate: *negate,
                    ignore_case: *ignore_case,
                })
            }
            _ => None,
        }
    }

    /// `e*` (greedy or lazy) appended after any mandatory copies. A loop-mark
    /// guards against an empty-matching body re-iterating forever
    /// (§22.2.2.5.1): each iteration records its start position and fails the
    /// back-edge if the body consumed nothing.
    ///
    /// When the body provably consumes at least one code point every iteration,
    /// that guard is unnecessary, so the loop drops the per-iteration `SetMark`
    /// and `CheckProgress` (and the mark slot) — two fewer instruction
    /// dispatches per matched character on the hot `\w+` / `[0-9]+` shape.
    fn compile_star(&mut self, node: &Node, greedy: bool, captures: &[u32]) {
        if consumes_input(node) {
            // Trailing-split loop: an entry split allows zero iterations, and a
            // second split *after* the body decides whether to re-iterate. This
            // keeps the back-edge a single `Split` instead of a `Jump` back to a
            // leading split, so each matched character pays one control dispatch
            // (the trailing split) plus the body — no separate jump.
            let entry = self.emit(Insn::Split(0, 0));
            let body = self.here();
            self.clear_captures(captures);
            self.compile(node);
            let back = self.emit(Insn::Split(0, 0));
            let out = self.here();
            let split = if greedy {
                Insn::Split(body, out)
            } else {
                Insn::Split(out, body)
            };
            self.insns[entry] = split.clone();
            self.insns[back] = split;
            return;
        }
        let mark = self.new_mark();
        let head = self.emit(Insn::SetMark(mark));
        let split = self.emit(Insn::Split(0, 0));
        let body = self.here();
        self.clear_captures(captures);
        self.compile(node);
        self.emit(Insn::CheckProgress(mark));
        self.emit(Insn::Jump(head));
        let out = self.here();
        self.insns[split] = if greedy {
            Insn::Split(body, out)
        } else {
            Insn::Split(out, body)
        };
    }

    /// `count` optional copies of `node` that may each bail to the end.
    ///
    /// §22.2.2.5.1 RepeatMatcher step 2.b fails an iteration whose minimum is
    /// already zero and which consumed nothing, so an optional copy of a body
    /// that can match empty carries a progress guard. Backtracking past the
    /// guard restores the slots the empty attempt wrote, which is how
    /// `(?:(?=(a))){0,1}` reports its group as unset while `{1,1}` reports it.
    fn compile_bounded(&mut self, node: &Node, count: u32, greedy: bool, captures: &[u32]) {
        let guard_empty = !consumes_input(node);
        let mut splits = Vec::with_capacity(count as usize);
        for _ in 0..count {
            splits.push(self.emit(Insn::Split(0, 0)));
            let mark = guard_empty.then(|| {
                let mark = self.new_mark();
                self.emit(Insn::SetMark(mark));
                mark
            });
            self.clear_captures(captures);
            self.compile(node);
            if let Some(mark) = mark {
                self.emit(Insn::CheckProgress(mark));
            }
        }
        let end = self.here();
        for s in splits {
            let body = s + 1;
            self.insns[s] = if greedy {
                Insn::Split(body, end)
            } else {
                Insn::Split(end, body)
            };
        }
    }

    fn compile_group(&mut self, kind: &GroupKind, body: &Node) {
        match kind {
            GroupKind::Capturing { index, .. } => {
                let slot = 2 * (*index as usize);
                // Backward matching reaches the group's end before its start,
                // so the saves swap to keep `start <= end`.
                let (first, last) = if self.backward {
                    (slot + 1, slot)
                } else {
                    (slot, slot + 1)
                };
                self.emit(Insn::Save(first));
                self.compile(body);
                self.emit(Insn::Save(last));
            }
            GroupKind::NonCapturing => self.compile(body),
            GroupKind::Lookahead { negate } => self.compile_look(false, *negate, body),
            GroupKind::Lookbehind { negate } => self.compile_look(true, *negate, body),
        }
    }

    fn clear_captures(&mut self, captures: &[u32]) {
        for index in captures {
            self.emit(Insn::ClearCapture(*index));
        }
    }

    fn compile_look(&mut self, behind: bool, negate: bool, body: &Node) {
        let look = self.emit(Insn::Look {
            negate,
            behind,
            entry: 0,
        });
        let jump = self.emit(Insn::Jump(0));
        let entry = self.here();
        // The body's direction is the assertion's own, not the enclosing
        // region's: a lookahead nested in a lookbehind matches forwards again.
        let outer = std::mem::replace(&mut self.backward, behind);
        self.compile(body);
        self.backward = outer;
        self.emit(Insn::LookMatch);
        let after = self.here();
        self.insns[look] = Insn::Look {
            negate,
            behind,
            entry,
        };
        self.insns[jump] = Insn::Jump(after);
    }
}

fn capture_indices(node: &Node) -> Vec<u32> {
    fn visit(node: &Node, out: &mut Vec<u32>) {
        match node {
            Node::Group { kind, body } => {
                if let GroupKind::Capturing { index, .. } = kind {
                    out.push(*index);
                }
                visit(body, out);
            }
            Node::Concat(nodes) | Node::Alternate(nodes) => {
                for node in nodes {
                    visit(node, out);
                }
            }
            Node::Repeat { node, .. } => visit(node, out),
            Node::Empty
            | Node::Char { .. }
            | Node::AnyChar { .. }
            | Node::Class { .. }
            | Node::Assert(_)
            | Node::BackRef { .. } => {}
        }
    }

    let mut out = Vec::new();
    visit(node, &mut out);
    out
}

/// Whether `node` can never match any subject.
///
/// Two shapes qualify: an empty non-negated class (`[]`, which §22.2.2 gives no
/// members), and a counted quantifier whose minimum exceeds what any subject
/// could supply — §22.2.1 puts no ceiling on the digits, so such a pattern is
/// writable. Conservative: anything unproven answers `false`.
fn never_matches(node: &Node) -> bool {
    match node {
        Node::Class { set, negate, .. } => {
            !*negate && set.code_points.is_empty() && set.strings.is_empty()
        }
        Node::Repeat { node, quant } => {
            (quant.min > crate::parser::MAX_REPEAT && consumes_input(node))
                || (quant.min >= 1 && never_matches(node))
        }
        Node::Concat(nodes) => nodes.iter().any(never_matches),
        Node::Alternate(nodes) => !nodes.is_empty() && nodes.iter().all(never_matches),
        Node::Group { kind, body } => match kind {
            GroupKind::Capturing { .. } | GroupKind::NonCapturing => never_matches(body),
            // A *negative* assertion around an unmatchable body always holds, so
            // only the positive forms inherit the failure.
            GroupKind::Lookahead { negate } | GroupKind::Lookbehind { negate } => {
                !*negate && never_matches(body)
            }
        },
        Node::Empty | Node::Char { .. } | Node::AnyChar { .. } | Node::Assert(_) => false,
        Node::BackRef { .. } => false,
    }
}

/// Whether `node` provably consumes at least one code point on every successful
/// match. Conservative: returns `false` whenever unsure, so an unbounded-loop
/// progress guard is only ever dropped when an empty iteration is impossible.
fn consumes_input(node: &Node) -> bool {
    match node {
        Node::Char { .. } | Node::AnyChar { .. } => true,
        // A class always consumes one code point unless it carries an empty
        // string alternative (`v`-mode `\q{}`).
        Node::Class { set, .. } => set.strings.is_empty(),
        Node::Group { kind, body } => match kind {
            GroupKind::Capturing { .. } | GroupKind::NonCapturing => consumes_input(body),
            // Lookarounds are zero-width.
            GroupKind::Lookahead { .. } | GroupKind::Lookbehind { .. } => false,
        },
        // A concatenation consumes if any element always consumes.
        Node::Concat(nodes) => nodes.iter().any(consumes_input),
        // An alternation consumes only if every branch always consumes.
        Node::Alternate(nodes) => !nodes.is_empty() && nodes.iter().all(consumes_input),
        // `e{n,…}` consumes iff `n >= 1` and `e` consumes; otherwise it may
        // match the empty string.
        Node::Repeat { node, quant } => quant.min >= 1 && consumes_input(node),
        Node::Empty | Node::Assert(_) | Node::BackRef { .. } => false,
    }
}
