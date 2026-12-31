//! Forward and reverse substring search over borrowed string storage.
//!
//! # Contents
//! - Word-at-a-time candidate scans at the subject's stored width.
//! - Exact code-unit equality for both same-width and mixed-width operands.
//!
//! # Invariants
//! Candidate positions already account for the full needle length. Both
//! operands stay borrowed for the search, which cannot allocate on the GC heap.
//! Positions count UTF-16 code units, including unpaired surrogates.
//!
//! # See also
//! - [`super::JsString`] owns range normalization and operand materialization.

use std::ops::Range;

use super::{CodeUnits, INDEX_OF_INTERRUPT_BUDGET, Interrupted};

pub(super) fn find<const REVERSE: bool>(
    subject: CodeUnits<'_>,
    needle: CodeUnits<'_>,
    mut candidates: Range<usize>,
    interrupt: Option<&crate::InterruptFlag>,
) -> Result<Option<u32>, Interrupted> {
    let first = needle.get(0).expect("nonempty needle");
    let len = needle.len();
    debug_assert!(candidates.end - 1 + len <= subject.len());
    let mut steps = 0u32;
    while !candidates.is_empty() {
        let window = subject.slice(candidates.clone());
        let relative = match window {
            CodeUnits::Latin1(bytes) => {
                let Ok(first) = u8::try_from(first) else {
                    return Ok(None);
                };
                if REVERSE {
                    crate::swar::rfind_byte(bytes, first)
                } else {
                    crate::swar::find_byte(bytes, first, 0)
                }
            }
            CodeUnits::Utf16(units) => {
                if REVERSE {
                    crate::swar::rfind_u16(units, first)
                } else {
                    crate::swar::find_u16(units, first, 0)
                }
            }
        };
        let Some(relative) = relative else {
            break;
        };
        let index = candidates.start + relative;
        if len == 1 || equal(subject.slice(index..index + len), needle) {
            return Ok(Some(index as u32));
        }
        let consumed = if REVERSE {
            let consumed = candidates.end - index;
            candidates.end = index;
            consumed
        } else {
            candidates.start = index + 1;
            relative + 1
        };
        steps = steps.saturating_add(consumed as u32);
        if steps >= INDEX_OF_INTERRUPT_BUDGET {
            if interrupt.is_some_and(crate::InterruptFlag::is_set) {
                return Err(Interrupted);
            }
            steps = 0;
        }
    }
    Ok(None)
}

fn equal(left: CodeUnits<'_>, right: CodeUnits<'_>) -> bool {
    match (left, right) {
        (CodeUnits::Latin1(a), CodeUnits::Latin1(b)) => a == b,
        (CodeUnits::Utf16(a), CodeUnits::Utf16(b)) => a == b,
        (CodeUnits::Latin1(bytes), CodeUnits::Utf16(units))
        | (CodeUnits::Utf16(units), CodeUnits::Latin1(bytes)) => bytes
            .iter()
            .zip(units)
            .all(|(&byte, &unit)| u16::from(byte) == unit),
    }
}
