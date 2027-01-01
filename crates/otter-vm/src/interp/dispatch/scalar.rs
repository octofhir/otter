//! Scalar evaluation from frozen operands and the current register bank.
//!
//! # Contents
//! - Register and immediate inputs are read once, including on a coercion miss.
//! - Dispatch selects each arithmetic operation and its operand shape.
//! - Numeric misses publish the PC before any observable conversion.
//! - [branch_taken] tests a condition independently of branch transfer.
//!
//! # Invariants
//! All inputs and feedback precede the destination write. A failed conversion
//! leaves its original operands in the register file. Numeric comparisons
//! produce a boxed boolean just like equality.
//!
//! # See also
//! [super] owns the PC, metering and the opcode match.

#![forbid(unsafe_code)]
use super::{
    BinaryOperator, CodeBlock, CodeBlockInstruction, CommittedValueError, Interpreter, NumberValue,
    Op, OpRun, OpStep, Value, WordInstruction,
};
use crate::arithmetic_dispatch::{self, UnaryNumeric};
use std::cell::Cell;

/// The last word of a scalar instruction is either a register or a signed
/// constant. The dispatch arm selects the format before reading the bank.
pub(super) fn operands<const IMM: bool>(
    inst: &WordInstruction,
    cells: &[Cell<Value>],
) -> (u16, Value, Value) {
    let (dst, left, right) = inst.triple();
    let lhs = cells[left as usize].get();
    let rhs = if IMM {
        Value::number_i32(right as i32)
    } else {
        cells[right as usize].get()
    };
    (dst, lhs, rhs)
}

impl Interpreter {
    /// All binary operations converge here only after ruling out Number
    /// pairs. The two inputs can alias the destination. Read neither again.
    pub(super) fn binary_miss(
        &mut self,
        run: &mut OpRun<'_, '_>,
        inst: CodeBlockInstruction<'_>,
        op: BinaryOperator,
        (dst, lhs, rhs): (u16, Value, Value),
        observe_result: bool,
    ) -> Result<OpStep, CommittedValueError> {
        let pc = inst.instruction_pc;
        let cell = run.tier.and_then(|f| f.feedback_recorder_at(pc as usize));
        if let Some(cell) = cell {
            cell.record_arith(lhs, rhs);
        }
        run.publish(pc);
        let site = if op == BinaryOperator::Add {
            Some(inst.allocation_site())
        } else {
            None
        };
        let value =
            self.binary_after_number_miss(run.activation.stack(), run.context, op, lhs, rhs, site)?;
        if observe_result && let Some(cell) = cell {
            cell.record_arith(value, value);
        }
        run.write_result(dst, value)
    }

    pub(super) fn unary_registers(
        &mut self,
        run: &mut OpRun<'_, '_>,
        pc: u32,
        dst: u16,
        src: u16,
        operation: UnaryNumeric,
    ) -> Result<OpStep, CommittedValueError> {
        let cell = if operation == UnaryNumeric::BitwiseNot {
            None
        } else {
            run.tier.and_then(|f| f.feedback_recorder_at(pc as usize))
        };
        let input = run.activation.frame().registers.cells()[src as usize].get();
        let value = if let Some(number) = input.as_number() {
            let result = operation.fold(number);
            if let Some(cell) = cell {
                cell.record_numeric(
                    number,
                    operation.feedback_step().map_or(number, NumberValue::Smi),
                    Some(result),
                );
            }
            Value::number(result)
        } else {
            if let Some(cell) = cell {
                cell.record_arith(input, operation.feedback_rhs(input));
            }
            run.publish(pc);
            let result =
                self.unary_numeric_value(run.activation.stack(), run.context, input, operation)?;
            if let Some(cell) = cell {
                cell.record_arith(result, result);
            }
            result
        };
        run.write_result(dst, value)
    }

    pub(super) fn equality_registers(
        &mut self,
        run: &mut OpRun<'_, '_>,
        inst: CodeBlockInstruction<'_>,
        (dst, lhs, rhs): (u16, Value, Value),
    ) -> Result<OpStep, CommittedValueError> {
        let pc = inst.instruction_pc;
        let negate = matches!(inst.op, Op::NotEqual | Op::NotEqualImm | Op::LooseNotEqual);
        let cell = run.tier.and_then(|f| f.feedback_recorder_at(pc as usize));
        let equal = if let Some((a, b)) = lhs.as_number().zip(rhs.as_number()) {
            if let Some(cell) = cell {
                cell.record_numeric(a, b, None);
            }
            a == b
        } else {
            if let Some(cell) = cell {
                cell.record_arith(lhs, rhs);
            }
            if matches!(inst.op, Op::LooseEqual | Op::LooseNotEqual) {
                match arithmetic_dispatch::probe_loose_equal(lhs, rhs, &self.gc_heap) {
                    Ok(result) => result,
                    Err(pair) => {
                        run.publish(pc);
                        self.coerce_loose_equal(run.activation.stack(), run.context, pair)?
                    }
                }
            } else {
                crate::abstract_ops::is_strictly_equal(&lhs, &rhs, &self.gc_heap)
            }
        };
        run.write_result(dst, Value::boolean(equal ^ negate))
    }
}

/// Test the branch at its own PC before any backedge poll.
pub(super) fn branch_taken(
    vm: &Interpreter,
    word: &WordInstruction,
    registers: &[Cell<Value>],
    index: usize,
    tier: Option<&CodeBlock>,
) -> bool {
    let value = || registers[word.direct_word(1) as usize].get();
    match word.op {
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
    }
}
