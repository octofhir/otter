//! Unary and update expression lowering.
//!
//! # Contents
//! - [`compile_unary`] — lowers unary expressions.
//! - [`compile_update`] — lowers prefix and postfix update expressions;
//!   [ResultUse] determines when the caller needs a snapshot.
//!
//! # Invariants
//! - Unary numeric operators run their own ToPrimitive / ToNumeric ladder, so
//!   no separate coercion instruction precedes them.
//! - A mutable update emits `ToNumeric` only when it is postfix and its value is
//!   read; a mutable own register binding is rewritten in place.
//! - Immutable updates read through the same TDZ owner as ordinary names and
//!   compute one numeric delta before their immutable PutValue outcome.
//!
//! # See also
//! - [`super`] — expression dispatch and shared helpers.

use super::member::{MemberUse, compile_member};
use super::{ExprValue, ResultUse, lower_expression};
use crate::identifier_reference::IdentifierUse;
use crate::*;
use oxc_ast::ast::{UnaryExpression, UpdateExpression};

pub(super) fn compile_unary(
    cx: &mut Compiler,
    u: &UnaryExpression<'_>,
) -> Result<ExprValue, CompileError> {
    let span = (u.span.start, u.span.end);
    // `delete obj.prop` is special: the operand isn't a
    // value-producing expression, it's a member reference.
    if matches!(u.operator, UnaryOperator::Delete) {
        let delete_arg = unwrap_ts_expr(&u.argument);
        if let Some(member) = delete_arg.as_member_expression() {
            return compile_member(cx, member, MemberUse::Delete, None)
                .map(|r| ExprValue::unknown(r.0));
        }
        if let Expression::ChainExpression(chain) = delete_arg {
            return compile_chain(cx, chain, MemberUse::Delete).map(|r| ExprValue::unknown(r.0));
        }
        if let Expression::Identifier(id) = delete_arg {
            return cx
                .emit_name_delete(id.name.as_str(), span)
                .map(ExprValue::unknown);
        }
        // §13.5.1.2 — `delete` on a non-Reference returns
        // `true`. The argument is still evaluated for side
        // effects, then we discard it.
        // <https://tc39.es/ecma262/#sec-delete-operator-runtime-semantics-evaluation>
        super::compile_effect(cx, delete_arg, span)?;
        let dst = cx.alloc_scratch();
        cx.emit_boolean(dst, true, span);
        return Ok(ExprValue::unknown(dst));
    }
    // §13.5.2 `void expr` — evaluate, discard, return `undefined`.
    // <https://tc39.es/ecma262/#sec-void-operator>
    if matches!(u.operator, UnaryOperator::Void) {
        super::compile_effect(cx, &u.argument, span)?;
        let dst = cx.alloc_scratch();
        cx.emit(Op::LoadUndefined, [Operand::Register(dst)], span);
        return Ok(ExprValue::unknown(dst));
    }
    // §13.5.3 `typeof` — the operand is evaluated with `typeof`'s own
    // unresolvable-reference rule (see [`typeof_operand`]).
    if matches!(u.operator, UnaryOperator::Typeof) {
        let mark = cx.scratch;
        let value = typeof_operand(cx, u, span)?;
        cx.reset_scratch(mark);
        let dst = cx.alloc_distinct(&[value]);
        cx.emit(
            Op::TypeOf,
            [Operand::Register(dst), Operand::Register(value)],
            span,
        );
        return Ok(ExprValue::unknown(dst));
    }
    // `-<numeric literal>` is notation for the negated number, not a runtime
    // operation: the operand needs no coercion and `Neg` cannot be observed.
    // Folding it here keeps a negative literal to one instruction, matching a
    // positive one.
    if matches!(u.operator, UnaryOperator::UnaryNegation)
        && let oxc_ast::ast::Expression::NumericLiteral(lit) = &u.argument
    {
        let dst = cx.alloc_scratch();
        let reg = crate::expr::literal::emit_number_constant(
            cx,
            -lit.value,
            (lit.span.start, lit.span.end),
            dst,
        );
        return Ok(ExprValue { reg, number: true });
    }
    let mark = cx.scratch;
    let inner = lower_expression(cx, &u.argument, None, ResultUse::Read(None), span)?;
    let op = match u.operator {
        UnaryOperator::UnaryNegation => Op::Neg,
        UnaryOperator::UnaryPlus => Op::ToNumber,
        UnaryOperator::LogicalNot => Op::LogicalNot,
        UnaryOperator::BitwiseNot => Op::BitwiseNot,
        other => {
            return Err(CompileError::Unsupported {
                node: format!("UnaryExpression ({other:?})"),
                span,
            });
        }
    };
    cx.reset_scratch(mark);
    let reg = cx.alloc_scratch();
    cx.emit(
        op,
        [Operand::Register(reg), Operand::Register(inner.reg)],
        span,
    );
    let number = op == Op::ToNumber || (matches!(op, Op::Neg | Op::BitwiseNot) && inner.number);
    Ok(ExprValue { reg, number })
}

/// Evaluate a `typeof` operand into a register.
///
/// §13.5.3 — `typeof Identifier` on an unresolvable reference yields
/// `"undefined"` rather than throwing ReferenceError, so the global-fallback
/// step becomes `LoadGlobalOrUndefined` and an unbound free identifier never
/// throws under `typeof`. Parentheses preserve the Reference, so `typeof (x)`
/// is the identifier form too. Shared by `typeof` itself and by the fused
/// `typeof x === "kind"` test.
///
/// <https://tc39.es/ecma262/#sec-typeof-operator>
pub(crate) fn typeof_operand(
    cx: &mut Compiler,
    u: &UnaryExpression<'_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let mut typeof_arg = &u.argument;
    while let Expression::ParenthesizedExpression(p) = typeof_arg {
        typeof_arg = &p.expression;
    }
    if let Expression::Identifier(id) = typeof_arg {
        return Ok(super::identifier::compile_identifier_reference(
            cx,
            id.name.as_str(),
            true,
            (id.span.start, id.span.end),
        )?
        .0);
    }
    compile_expr(cx, &u.argument, span)
}

pub(super) fn compile_update(
    cx: &mut Compiler,
    u: &UpdateExpression<'_>,
    result: ResultUse,
) -> Result<ExprValue, CompileError> {
    let span = (u.span.start, u.span.end);
    let delta = match u.operator {
        UpdateOperator::Increment => 1,
        UpdateOperator::Decrement => -1,
    };
    // Resolve the reference once, before ToNumeric can run user code.
    if let SimpleAssignmentTarget::StaticMemberExpression(member) = &u.argument
        && is_invalid_assignment_target_member(member)
    {
        return compile_invalid_assignment_target(cx, &member.object, span).map(ExprValue::unknown);
    }
    let target = PreparedAssignmentTarget::prepare(
        cx,
        &u.argument,
        IdentifierUse::ReadModifyWrite,
        Some(u.span.end),
        span,
    )?;
    let id = target.identifier();
    let number = id
        .and_then(|id| id.local_binding())
        .is_some_and(|binding| binding.type_hint == TypeHint::Number);
    let direct = id.and_then(|id| id.register(cx));
    let old = direct.unwrap_or_else(|| target.load(cx, span));

    // §13.4.2.1 / §13.4.3.1 — the new value is ToNumeric(old) ± 1 in the
    // operand's own numeric type, and `Increment` runs that ToNumeric
    // itself. Only a postfix update whose value is read keeps
    // ToNumeric(old) as a value of its own.
    let postfix_value = (!u.prefix && !matches!(result, ResultUse::Discard)).then(|| {
        let cur = cx.alloc_scratch();
        cx.emit(
            Op::ToNumeric,
            [Operand::Register(cur), Operand::Register(old)],
            span,
        );
        cur
    });
    let next = direct.unwrap_or_else(|| cx.alloc_scratch());
    cx.emit(
        Op::Increment,
        [
            Operand::Register(next),
            Operand::Register(postfix_value.unwrap_or(old)),
            Operand::Imm32(delta),
        ],
        span,
    );
    let updated = target.commit(
        cx,
        next,
        direct,
        if u.prefix { result } else { ResultUse::Discard },
        span,
    );
    Ok(ExprValue {
        reg: postfix_value.unwrap_or(updated),
        number,
    })
}
