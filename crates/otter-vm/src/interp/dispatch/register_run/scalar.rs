//! Scalar evaluation from frozen operands and the current register bank.
//!
//! # Contents
//! - [binary_inputs] decodes register and immediate forms before evaluation.
//! - [unary] returns its value before the destination write.
//! - [equality] preserves the operands on a coercing miss.
//!
//! # Invariants
//! All inputs and feedback precede the destination write. A failed conversion
//! leaves its original operands in the register file. Numeric comparisons
//! produce a boxed boolean just like equality.
//!
//! # See also
//! [super::Block] owns opcode selection and [super::flow] evaluates branch conditions.

#![forbid(unsafe_code)]
use super::{
    Action, BinaryOperator, Cell, CodeBlock, Interpreter, LooseCoercion, NumberValue, Op,
    UnaryNumeric, Value, WordInstruction, arithmetic_dispatch,
};

#[inline]
fn binary_inputs(registers: &[Cell<Value>], inst: &WordInstruction) -> (u16, Value, Value, bool) {
    let immediate = matches!(
        inst.op,
        Op::AddImm | Op::SubImm | Op::BitwiseAndImm | Op::LessThanImm
    );
    let (dst, left, right) = inst.triple();
    let lhs = registers[left as usize].get();
    let rhs = if immediate {
        Value::number_i32(right as i32)
    } else {
        registers[right as usize].get()
    };
    (dst, lhs, rhs, immediate)
}

#[inline(always)]
pub(super) fn binary(
    registers: &[Cell<Value>],
    inst: &WordInstruction,
    index: usize,
    tier: Option<&CodeBlock>,
    operator: BinaryOperator,
) -> Action<'static> {
    let (dst, lhs, rhs, immediate) = binary_inputs(registers, inst);
    let comparison = matches!(
        operator,
        BinaryOperator::LessThan
            | BinaryOperator::LessEq
            | BinaryOperator::GreaterThan
            | BinaryOperator::GreaterEq
    );
    let record = !comparison && !immediate;
    let cell = tier.and_then(|f| f.feedback_recorder_at(index));
    let pair = if let Some((a, b)) = lhs.int32_pair(rhs) {
        Some((NumberValue::Smi(a), NumberValue::Smi(b)))
    } else {
        lhs.as_number().zip(rhs.as_number())
    };
    let Some((a, b)) = pair else {
        if let Some(cell) = cell {
            cell.record_arith(lhs, rhs);
        }
        return Action::Binary(operator, lhs, rhs, record);
    };
    let value = if comparison {
        if let Some(cell) = cell {
            cell.record_numeric(a, b, None);
        }
        Value::boolean(arithmetic_dispatch::compare_numbers(operator, a, b))
    } else {
        let result = arithmetic_dispatch::fold_numbers(operator, a, b);
        if let Some(cell) = cell {
            cell.record_numeric(a, b, record.then_some(result));
        }
        Value::number(result)
    };
    registers[dst as usize].set(value);
    Action::Fallthrough
}

#[inline(always)]
pub(super) fn unary(
    inst: &WordInstruction,
    registers: &[Cell<Value>],
    index: usize,
    tier: Option<&CodeBlock>,
) -> Result<Value, (UnaryNumeric, Value)> {
    let op = inst.op;

    let read = |reg: u32| registers[reg as usize].get();

    let (input, operation) = match op {
        Op::Neg => (read(inst.direct_word(1)), UnaryNumeric::Neg),
        Op::BitwiseNot => (read(inst.direct_word(1)), UnaryNumeric::BitwiseNot),
        Op::Increment => {
            let (_, src, step) = inst.triple();
            (
                registers[src as usize].get(),
                UnaryNumeric::Increment(step as i32),
            )
        }
        _ => unreachable!(),
    };
    let cell = if op == Op::BitwiseNot {
        None
    } else {
        tier.and_then(|f| f.feedback_recorder_at(index))
    };
    let Some(number) = input.as_number() else {
        if let Some(cell) = cell {
            cell.record_arith(input, operation.feedback_rhs(input));
        }
        return Err((operation, input));
    };
    let result = operation.fold(number);
    if let Some(cell) = cell {
        cell.record_numeric(
            number,
            operation.feedback_step().map_or(number, NumberValue::Smi),
            Some(result),
        );
    }
    Ok(Value::number(result))
}

#[inline(always)]
pub(super) fn equality(
    inst: &WordInstruction,
    registers: &[Cell<Value>],
    index: usize,
    tier: Option<&CodeBlock>,
    vm: &Interpreter,
) -> Result<bool, LooseCoercion> {
    let op = inst.op;

    let (_, left, right) = inst.triple();
    let lhs = registers[left as usize].get();
    let rhs = if matches!(op, Op::EqualImm | Op::NotEqualImm) {
        Value::number_i32(right as i32)
    } else {
        registers[right as usize].get()
    };
    let cell = tier.and_then(|f| f.feedback_recorder_at(index));
    let equal = if let Some((a, b)) = lhs.as_number().zip(rhs.as_number()) {
        if let Some(cell) = cell {
            cell.record_numeric(a, b, None);
        }
        a == b
    } else {
        if let Some(cell) = cell {
            cell.record_arith(lhs, rhs);
        }
        if matches!(op, Op::LooseEqual | Op::LooseNotEqual) {
            arithmetic_dispatch::probe_loose_equal(lhs, rhs, &vm.gc_heap)?
        } else {
            crate::abstract_ops::is_strictly_equal(&lhs, &rhs, &vm.gc_heap)
        }
    };
    Ok(equal ^ matches!(op, Op::NotEqual | Op::NotEqualImm | Op::LooseNotEqual))
}
