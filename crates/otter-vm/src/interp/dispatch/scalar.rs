//! Scalar evaluation from frozen operands and the current register bank.
//!
//! # Contents
//! - Register and immediate inputs are read once, including on a coercion miss.
//! - Each arithmetic site retains its feedback cell through completion.
//! - [branch_taken] tests a condition independently of branch transfer.
//!
//! # Invariants
//! All inputs and feedback precede the destination write. A failed conversion
//! leaves its original operands in the register file. Numeric comparisons
//! produce a boxed boolean just like equality.
//!
//! # See also
//! [super] owns the PC, metering and the single opcode match.

#![forbid(unsafe_code)]
use super::{
    BinaryOperator, CodeBlock, CodeBlockInstruction, CommittedValueError, Interpreter, NumberValue,
    Op, OpRun, OpStep, Value, WordInstruction,
};
use crate::arithmetic_dispatch::{self, UnaryNumeric};
use std::cell::Cell;

impl Interpreter {
    /// Do not retain a register borrow across an effect. The feedback vector
    /// belongs to the admitted code and stays live for the entire operation.
    pub(super) fn binary_registers(
        &mut self,
        run: &mut OpRun<'_, '_>,
        inst: CodeBlockInstruction<'_>,
        op: BinaryOperator,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, left, right) = inst.triple();
        let immediate = matches!(
            inst.op,
            Op::AddImm | Op::SubImm | Op::BitwiseAndImm | Op::LessThanImm
        );
        let cells = run.activation.frame().registers.cells();
        let lhs = cells[left as usize].get();
        let rhs = if immediate {
            Value::number_i32(right as i32)
        } else {
            cells[right as usize].get()
        };
        let pc = inst.instruction_pc;
        let cell = run.tier.and_then(|f| f.feedback_recorder_at(pc as usize));
        let pair = if let Some((a, b)) = lhs.int32_pair(rhs) {
            Some((NumberValue::Smi(a), NumberValue::Smi(b)))
        } else {
            lhs.as_number().zip(rhs.as_number())
        };
        if let Some((a, b)) = pair {
            let result = if op.is_comparison() {
                if let Some(cell) = cell {
                    cell.record_numeric(a, b, None);
                }
                Value::boolean(arithmetic_dispatch::compare_numbers(op, a, b))
            } else {
                let result = arithmetic_dispatch::fold_numbers(op, a, b);
                if let Some(cell) = cell {
                    cell.record_numeric(a, b, (!immediate).then_some(result));
                }
                Value::number(result)
            };
            cells[dst as usize].set(result);
            return Ok(OpStep::Next);
        }
        if let Some(cell) = cell {
            cell.record_arith(lhs, rhs);
        }
        run.publish(pc);
        let site = if op == BinaryOperator::Add {
            run.function.allocation_site_at(pc as usize)
        } else {
            None
        };
        let value =
            self.binary_after_number_miss(run.activation.stack(), run.context, op, lhs, rhs, site)?;
        if let Some(cell) = cell
            && !immediate
            && !op.is_comparison()
        {
            cell.record_arith(value, value);
        }
        run.write_result(dst, value)
    }

    pub(super) fn unary_registers(
        &mut self,
        run: &mut OpRun<'_, '_>,
        inst: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, src, operation) = match inst.op {
            Op::Neg => (
                inst.first_register(),
                inst.direct_word(1) as u16,
                UnaryNumeric::Neg,
            ),
            Op::BitwiseNot => (
                inst.first_register(),
                inst.direct_word(1) as u16,
                UnaryNumeric::BitwiseNot,
            ),
            Op::Increment => {
                let (dst, src, step) = inst.triple();
                (dst, src, UnaryNumeric::Increment(step as i32))
            }
            _ => unreachable!("unary numeric instruction"),
        };
        let pc = inst.instruction_pc;
        let cell = if inst.op == Op::BitwiseNot {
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
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, left, right) = inst.triple();
        let registers = run.activation.frame().registers.cells();
        let lhs = registers[left as usize].get();
        let rhs = if matches!(inst.op, Op::EqualImm | Op::NotEqualImm) {
            Value::number_i32(right as i32)
        } else {
            registers[right as usize].get()
        };
        let pc = inst.instruction_pc;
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
        let negate = matches!(inst.op, Op::NotEqual | Op::NotEqualImm | Op::LooseNotEqual);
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
