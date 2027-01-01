//! Binary-family expression lowering.
//!
//! # Contents
//! - [`compile_binary`] — lowers ordinary binary expressions.
//! - [`compile_logical`] — lowers logical short-circuit expressions.
//! - [`compile_private_in`] — lowers private-name membership probes.
//! - [finish_binary] selects the RHS form and result for expressions,
//!   compound assignments and switch selectors.
//!
//! # Invariants
//! - Left-to-right evaluation and observable coercion order are preserved.
//! - An explicit destination changes only the final result location; operand
//!   values remain independent snapshots.
//! - An immediate RHS cannot share its destination with the left operand.
//! - Numeric hints propagate with emitted operands, never through a separate AST walk.
//! - Logical branches converge on one reserved result register.
//!
//! # See also
//! - [`super`] — expression dispatch and shared helpers.

use super::{ExprValue, ResultUse, compile_operand, literal::i32_from_f64, lower_expression};
use crate::*;
use otter_bytecode::scalar_semantics::{BinaryOperator as Scalar, immediate_variant};
use oxc_ast::ast::{BinaryExpression, Expression, LogicalExpression, PrivateInExpression};

/// The signed 32-bit value of an integer-valued numeric literal operand,
/// including a negated one (`x - 1`, `x + -14`), or `None` when the operand is
/// outside the signed range. Negative zero requires the full Number encoding.
fn integer_immediate(expr: &Expression<'_>) -> Option<i32> {
    match expr {
        Expression::ParenthesizedExpression(p) => integer_immediate(&p.expression),
        Expression::NumericLiteral(lit) => i32_from_f64(lit.value),
        Expression::UnaryExpression(u)
            if matches!(u.operator, oxc_ast::ast::UnaryOperator::UnaryNegation) =>
        {
            match &u.argument {
                Expression::NumericLiteral(lit) => i32_from_f64(-lit.value),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A private scratch result can hold the left value during the RHS.
pub(crate) fn compile_logical(
    cx: &mut Compiler,
    l: &LogicalExpression<'_>,
    destination: Option<u16>,
) -> Result<u16, CompileError> {
    let span = (l.span.start, l.span.end);
    // A binding may still be read by the RHS (`var x = 0 || x`).
    let Some(destination) = destination else {
        let dst = cx.alloc_scratch();
        branch_operand_into(cx, &l.left, dst, span)?;
        let skip = super::emit_short_circuit(cx, l.operator, dst, span);
        branch_operand_into(cx, &l.right, dst, span)?;
        cx.patch_branch_to_here(skip);
        return Ok(dst);
    };
    let mark = cx.scratch;
    let left = compile_operand(cx, &l.left, None, span)?;
    let skip = if left == destination {
        super::emit_short_circuit(cx, l.operator, left, span)
    } else {
        let rhs = super::emit_logical_rhs_branch(cx, l.operator, left, span);
        cx.emit_move(destination, left, span);
        let end = cx.emit_branch_placeholder(Op::Jump, None, span);
        cx.patch_branch_to_here(rhs);
        end
    };
    cx.reset_scratch(mark);
    branch_operand_into(cx, &l.right, destination, span)?;
    cx.patch_branch_to_here(skip);
    Ok(destination)
}

/// Write the selected branch directly when its source is a plain frame slot.
pub(super) fn branch_operand_into(
    cx: &mut Compiler,
    expr: &Expression<'_>,
    destination: u16,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let mark = cx.scratch;
    super::compile_expr_to(cx, expr, None, Some(destination), span)?;
    cx.reset_scratch(mark);
    Ok(())
}

pub(crate) fn compile_private_in(
    cx: &mut Compiler,
    p: &PrivateInExpression<'_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let _ = span;
    let pspan = (p.span.start, p.span.end);
    let key_reg = crate::class::load_private_key(cx, None, p.left.name.as_str(), pspan)?;
    let obj_reg = compile_expr(cx, &p.right, pspan)?;
    let dst = cx.alloc_scratch();
    cx.emit(
        Op::HasProperty,
        [
            Operand::Register(dst),
            Operand::Register(key_reg),
            Operand::Register(obj_reg),
        ],
        pspan,
    );
    Ok(dst)
}

/// Oxc maps a compound assignment to its underlying binary operator.
/// Both syntax forms therefore select the same word before RHS lowering.
pub(crate) fn binary_opcode(operator: BinaryOperator) -> Op {
    match operator {
        BinaryOperator::Addition => Op::Add,
        BinaryOperator::Subtraction => Op::Sub,
        BinaryOperator::Multiplication => Op::Mul,
        BinaryOperator::Division => Op::Div,
        BinaryOperator::Remainder => Op::Rem,
        BinaryOperator::Exponential => Op::Pow,
        BinaryOperator::BitwiseAnd => Op::BitwiseAnd,
        BinaryOperator::BitwiseOR => Op::BitwiseOr,
        BinaryOperator::BitwiseXOR => Op::BitwiseXor,
        BinaryOperator::ShiftLeft => Op::Shl,
        BinaryOperator::ShiftRight => Op::Shr,
        BinaryOperator::ShiftRightZeroFill => Op::Ushr,
        BinaryOperator::StrictEquality => Op::Equal,
        BinaryOperator::StrictInequality => Op::NotEqual,
        BinaryOperator::Equality => Op::LooseEqual,
        BinaryOperator::Inequality => Op::LooseNotEqual,
        BinaryOperator::LessThan => Op::LessThan,
        BinaryOperator::LessEqualThan => Op::LessEq,
        BinaryOperator::GreaterThan => Op::GreaterThan,
        BinaryOperator::GreaterEqualThan => Op::GreaterEq,
        BinaryOperator::Instanceof => Op::Instanceof,
        // §13.10.1 `RelationalExpression in ShiftExpression`.
        // <https://tc39.es/ecma262/#sec-relational-operators-runtime-semantics-evaluation>
        BinaryOperator::In => Op::HasProperty,
    }
}

pub(super) fn compile_binary(
    cx: &mut Compiler,
    b: &BinaryExpression<'_>,
    destination: Option<u16>,
) -> Result<ExprValue, CompileError> {
    let span = (b.span.start, b.span.end);
    let mark = cx.scratch;
    let op = binary_opcode(b.operator);
    // `"name" in object` with a literal, non-index name is a presence test
    // on a constant key: a named site whose load inline cache answers
    // presence by the receiver's shape. The literal has no effect and its
    // ToPropertyKey is itself, so only the object operand is evaluated.
    if op == Op::HasProperty
        && let Expression::StringLiteral(name) = &b.left
        && let Some(name) = cx.module.literal_name(name)
        && is_named_key(name)
    {
        let object = compile_expr(cx, &b.right, span)?;
        cx.reset_scratch(mark);
        let dst = match destination {
            Some(dst) => dst,
            None => cx.alloc_distinct(&[object]),
        };
        let name = cx.module.intern_name(name);
        cx.emit(
            Op::HasNamedProperty,
            [
                Operand::Register(dst),
                Operand::Register(object),
                Operand::ConstIndex(name),
            ],
            span,
        );
        return Ok(ExprValue::unknown(dst));
    }
    // `typeof x === "kind"` (and `!==`, `==`, `!=`, either side) against one
    // of the eight `typeof` spellings is a type test, not a string compare:
    // no result string is produced. The literal side has no effect, so
    // evaluating only the `typeof` operand keeps the order.
    if matches!(
        op,
        Op::Equal | Op::NotEqual | Op::LooseEqual | Op::LooseNotEqual
    ) && let Some((unary, kind)) = typeof_literal_pair(&b.left, &b.right)
    {
        let test = otter_bytecode::TypeOfTest {
            kind,
            negate: matches!(op, Op::NotEqual | Op::LooseNotEqual),
        };
        let value = crate::expr::unary::typeof_operand(cx, unary, span)?;
        cx.reset_scratch(mark);
        let dst = match destination {
            Some(dst) => dst,
            None => cx.alloc_distinct(&[value]),
        };
        cx.emit(
            Op::TestTypeOf,
            [
                Operand::Register(dst),
                Operand::Register(value),
                Operand::Imm32(test.encode()),
            ],
            span,
        );
        return Ok(ExprValue::unknown(dst));
    }
    let left = if matches!(op, Op::HasProperty | Op::Instanceof) {
        ExprValue::unknown(compile_expr(cx, &b.left, span)?)
    } else {
        lower_expression(cx, &b.left, None, ResultUse::Read(Some(b.span.end)), span)?
    };
    finish_binary(cx, op, left, &b.right, mark, destination, span)
}

/// The destination or reference was reserved before evaluating the RHS.
/// Keep its lifetime outside the range of reusable operand temporaries.
pub(crate) fn compile_binary_rhs(
    cx: &mut Compiler,
    op: Op,
    left: u16,
    right: &Expression<'_>,
    destination: Option<u16>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    Ok(finish_binary(
        cx,
        op,
        ExprValue::unknown(left),
        right,
        cx.scratch,
        destination,
        span,
    )?
    .reg)
}

fn finish_binary(
    cx: &mut Compiler,
    op: Op,
    left: ExprValue,
    right: &Expression<'_>,
    mark: u16,
    destination: Option<u16>,
    span: (u32, u32),
) -> Result<ExprValue, CompileError> {
    let lhs = left.reg;
    // An in-place update must preserve its input until completion. The
    // register form permits that alias. An immediate form reserves dst.
    let (encoded, rhs, number) = if destination != Some(lhs)
        && let Some(imm) = immediate_variant(op)
        && let Some(literal) = integer_immediate(right)
    {
        (imm, Operand::Imm32(literal), left.number)
    } else {
        let value = if matches!(op, Op::HasProperty | Op::Instanceof) {
            ExprValue::unknown(compile_expr(cx, right, span)?)
        } else {
            lower_expression(cx, right, None, ResultUse::Read(None), span)?
        };
        (
            op,
            Operand::Register(value.reg),
            left.number && value.number,
        )
    };
    cx.reset_scratch(mark);
    let reg = destination.unwrap_or_else(|| match rhs {
        Operand::Register(other) => cx.alloc_distinct(&[lhs, other]),
        _ => cx.alloc_distinct(&[lhs]),
    });
    // Only guarded numeric sites accept an annotation seed. Comparisons
    // consume one but return Boolean. Unsigned shift has the opposite rule.
    let scalar = Scalar::from_opcode(op);
    if number
        && (scalar.is_some_and(|s| s != Scalar::Ushr) || matches!(op, Op::Equal | Op::NotEqual))
    {
        cx.mark_number_hint_site();
    }
    cx.emit(
        encoded,
        [Operand::Register(reg), Operand::Register(lhs), rhs],
        span,
    );
    Ok(ExprValue {
        reg,
        number: number && scalar.is_some_and(|s| !s.is_comparison()),
    })
}

/// `typeof <operand>` compared with a string literal that spells one of the
/// eight `typeof` results, in either operand order.
fn typeof_literal_pair<'a, 'b>(
    left: &'b Expression<'a>,
    right: &'b Expression<'a>,
) -> Option<(
    &'b oxc_ast::ast::UnaryExpression<'a>,
    otter_bytecode::TypeOfKind,
)> {
    fn unwrap<'a, 'b>(expr: &'b Expression<'a>) -> &'b Expression<'a> {
        let mut expr = expr;
        while let Expression::ParenthesizedExpression(p) = expr {
            expr = &p.expression;
        }
        expr
    }
    let pair = |typeof_side: &'b Expression<'a>, literal_side: &'b Expression<'a>| {
        let Expression::UnaryExpression(unary) = unwrap(typeof_side) else {
            return None;
        };
        if unary.operator != oxc_ast::ast::UnaryOperator::Typeof {
            return None;
        }
        let Expression::StringLiteral(literal) = unwrap(literal_side) else {
            return None;
        };
        let kind = otter_bytecode::TypeOfKind::from_name(literal.value.as_str()?)?;
        Some((unary.as_ref(), kind))
    };
    pair(left, right).or_else(|| pair(right, left))
}

/// Whether a literal key is a named property rather than an array index,
/// spelled as UTF-8; an unpaired surrogate keeps the general UTF-16 path.
fn is_named_key(key: &str) -> bool {
    !key.contains('\u{FFFD}')
        && !key
            .parse::<u32>()
            .is_ok_and(|index| index != u32::MAX && index.to_string() == key)
}
