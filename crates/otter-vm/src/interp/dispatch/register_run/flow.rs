//! Branch decisions for the current bytecode instruction.
//!
//! # Contents
//! [branch] reads the condition and returns the taken displacement.
//!
//! # Invariants
//! Feedback belongs to the branch PC. The caller applies the displacement
//! and polls for interrupts before committing a backedge.
//!
//! # See also
//! [crate::interp::dispatch] owns the active PC and commits transfers.

#![forbid(unsafe_code)]

use super::{CodeBlock, Interpreter, Op, Value, WordInstruction};
use std::cell::Cell;

pub(in crate::interp::dispatch) fn branch(
    vm: &Interpreter,
    word: &WordInstruction,
    registers: &[Cell<Value>],
    index: usize,
    tier: Option<&CodeBlock>,
) -> Option<i32> {
    let value = || registers[word.direct_word(1) as usize].get();
    let taken = match word.op {
        Op::Jump => true,
        Op::JumpIfNullish => value().is_nullish(),
        Op::JumpIfTrue | Op::JumpIfFalse => {
            let taken = value().to_boolean(&vm.gc_heap) == (word.op == Op::JumpIfTrue);
            if let Some(cell) = tier.and_then(|function| function.feedback_recorder_at(index)) {
                cell.record_branch(taken);
            }
            taken
        }
        _ => unreachable!("branch dispatch"),
    };
    taken.then(|| word.direct_word(0) as i32)
}
