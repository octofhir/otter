//! Parse a replacement template once and project it over each match.
//!
//! # Contents
//! - A literal range stays a view of the replacement string.
//! - Captures, prefixes and suffixes turn into runs of the subject.
//!
//! # Invariants
//! - The plan owns only scalar offsets and group indices.
//! - A duplicate name selects the first participating alternative.
//! - An unrecognized substitution remains part of the next literal range.
//!
//! # See also
//! - The parent module owns the match stream and the rooted result allocation.

use std::ops::Range;

use smallvec::SmallVec;

use super::{SUBJECT, TEMPLATE, run};
use crate::string::{CodeUnits, gc_body::SpliceRun};

enum Piece {
    Literal(SpliceRun),
    Whole,
    Prefix,
    Suffix,
    Capture(usize),
    Named(Range<usize>),
}

/// ECMA-262 GetSubstitution, with group numbers resolved during parsing.
pub(super) struct Expansion {
    pieces: SmallVec<[Piece; 8]>,
    named_groups: SmallVec<[usize; 4]>,
}

impl Expansion {
    pub(super) fn parse(template: CodeUnits<'_>, groups: usize, names: &[String]) -> Self {
        const DOLLAR: u16 = b'$' as u16;
        let digit = |unit: u16| {
            (u16::from(b'0')..=u16::from(b'9'))
                .contains(&unit)
                .then(|| usize::from(unit - u16::from(b'0')))
        };
        let group = |index: usize| (index > 0 && index <= groups).then_some(index);
        let named = names.iter().any(|name| !name.is_empty());
        let mut pieces = SmallVec::new();
        let mut named_groups = SmallVec::new();
        let mut literal = 0;
        let mut i = 0;
        while let Some(unit) = template.get(i) {
            let Some(next) = template.get(i + 1).filter(|_| unit == DOLLAR) else {
                i += 1;
                continue;
            };
            let (piece, resume, advance) = match next {
                DOLLAR => (None, i + 1, i + 2),
                0x26 => (Some(Piece::Whole), i + 2, i + 2),
                0x60 => (Some(Piece::Prefix), i + 2, i + 2),
                0x27 => (Some(Piece::Suffix), i + 2, i + 2),
                _ if digit(next).is_some() => {
                    let first = digit(next).expect("digit");
                    let second = template.get(i + 2).and_then(digit);
                    let (index, advance) = match second.and_then(|n| group(first * 10 + n)) {
                        Some(index) => (Some(index), i + 3),
                        None => (group(first), i + 2),
                    };
                    let Some(index) = index else {
                        i = advance;
                        continue;
                    };
                    (Some(Piece::Capture(index)), advance, advance)
                }
                0x3c if named => {
                    let close =
                        (i + 2..template.len()).find(|&j| template.get(j) == Some(u16::from(b'>')));
                    let Some(close) = close else {
                        i += 1;
                        continue;
                    };
                    let name: String =
                        char::decode_utf16((i + 2..close).filter_map(|j| template.get(j)))
                            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                            .collect();
                    let start = named_groups.len();
                    named_groups.extend(names.iter().enumerate().filter_map(
                        |(index, candidate)| (candidate == &name).then_some(index + 1),
                    ));
                    (
                        Some(Piece::Named(start..named_groups.len())),
                        close + 1,
                        close + 1,
                    )
                }
                _ => {
                    i += 2;
                    continue;
                }
            };
            if i > literal {
                pieces.push(Piece::Literal(run(TEMPLATE, literal..i)));
            }
            if let Some(piece) = piece {
                pieces.push(piece);
            }
            literal = resume;
            i = advance;
        }
        if template.len() > literal {
            pieces.push(Piece::Literal(run(TEMPLATE, literal..template.len())));
        }
        Self {
            pieces,
            named_groups,
        }
    }

    pub(super) fn append(
        &self,
        runs: &mut SmallVec<[SpliceRun; 16]>,
        subject_len: usize,
        matched: otter_regex::MatchSlots<'_>,
    ) {
        let matched_range = matched.range();
        for piece in &self.pieces {
            let range = match piece {
                Piece::Literal(literal) => {
                    runs.push(*literal);
                    continue;
                }
                Piece::Whole => Some(matched_range.clone()),
                Piece::Prefix => Some(0..matched_range.start),
                Piece::Suffix => Some(matched_range.end.min(subject_len)..subject_len),
                Piece::Capture(index) => matched.group(*index),
                Piece::Named(range) => self.named_groups[range.clone()]
                    .iter()
                    .find_map(|&index| matched.group(index)),
            };
            if let Some(range) = range.filter(|range| !range.is_empty()) {
                runs.push(run(SUBJECT, range));
            }
        }
    }
}
