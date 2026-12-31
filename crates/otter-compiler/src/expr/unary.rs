//! Unary and update expression lowering.
//!
//! # Contents
//! - [`compile_unary`] — lowers unary expressions.
//! - [`compile_update`] — lowers prefix and postfix update expressions;
//!   [`UpdateUse`] says whether the value is read.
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
use crate::assignment_reference::{IdentifierUse, PreparedIdentifierTarget};
use crate::*;
use oxc_ast::ast::{UnaryExpression, UpdateExpression};

pub(crate) fn compile_unary(
    cx: &mut Compiler,
    u: &UnaryExpression<'_>,
) -> Result<u16, CompileError> {
    let span = (u.span.start, u.span.end);
    // `delete obj.prop` is special: the operand isn't a
    // value-producing expression, it's a member reference.
    if matches!(u.operator, UnaryOperator::Delete) {
        let delete_arg = unwrap_ts_expr(&u.argument);
        if let Some(member) = delete_arg.as_member_expression() {
            return compile_member(cx, member, MemberUse::Delete, None).map(|r| r.0);
        }
        if let Expression::ChainExpression(chain) = delete_arg {
            return compile_chain(cx, chain, MemberUse::Delete).map(|r| r.0);
        }
        if let Expression::Identifier(id) = delete_arg {
            return cx.emit_name_delete(id.name.as_str(), span);
        }
        // §13.5.1.2 — `delete` on a non-Reference returns
        // `true`. The argument is still evaluated for side
        // effects, then we discard it.
        // <https://tc39.es/ecma262/#sec-delete-operator-runtime-semantics-evaluation>
        super::compile_effect(cx, delete_arg, span)?;
        let dst = cx.alloc_scratch();
        cx.emit_boolean(dst, true, span);
        return Ok(dst);
    }
    // §13.5.2 `void expr` — evaluate, discard, return `undefined`.
    // <https://tc39.es/ecma262/#sec-void-operator>
    if matches!(u.operator, UnaryOperator::Void) {
        super::compile_effect(cx, &u.argument, span)?;
        let dst = cx.alloc_scratch();
        cx.emit(Op::LoadUndefined, [Operand::Register(dst)], span);
        return Ok(dst);
    }
    // §13.5.3 `typeof` — the operand is evaluated with `typeof`'s own
    // unresolvable-reference rule (see [`typeof_operand`]).
    if matches!(u.operator, UnaryOperator::Typeof) {
        let mark = cx.scratch;
        let value = typeof_operand(cx, u, span)?;
        cx.reset_scratch(mark);
        let dst = distinct_result_register(cx, value);
        cx.emit(
            Op::TypeOf,
            [Operand::Register(dst), Operand::Register(value)],
            span,
        );
        return Ok(dst);
    }
    // `-<numeric literal>` is notation for the negated number, not a runtime
    // operation: the operand needs no coercion and `Neg` cannot be observed.
    // Folding it here keeps a negative literal to one instruction, matching a
    // positive one.
    if matches!(u.operator, UnaryOperator::UnaryNegation)
        && let oxc_ast::ast::Expression::NumericLiteral(lit) = &u.argument
    {
        let dst = cx.alloc_scratch();
        return Ok(crate::expr::literal::emit_number_constant(
            cx,
            -lit.value,
            (lit.span.start, lit.span.end),
            dst,
        ));
    }
    // The operand (and its ToPrimitive temp) is dead once the unary op
    // has read it, so recycle the range into `dst`. See
    // `FunctionContext::reset_scratch`.
    let mark = cx.scratch;
    let inner = super::compile_operand(cx, &u.argument, None, span)?;
    let op = match u.operator {
        UnaryOperator::UnaryNegation => Op::Neg,
        UnaryOperator::UnaryPlus => Op::ToNumber,
        UnaryOperator::LogicalNot => Op::LogicalNot,
        UnaryOperator::BitwiseNot => Op::BitwiseNot,
        UnaryOperator::Typeof => Op::TypeOf,
        other => {
            return Err(CompileError::Unsupported {
                node: format!("UnaryExpression ({other:?})"),
                span,
            });
        }
    };
    // §13.5.4–13.5.7 — unary `+`, `-`, `~` run the full ToNumber /
    // ToNumeric ladder (ToPrimitive(number) for an object) inside the
    // operator; LogicalNot and TypeOf take their argument as-is.
    // <https://tc39.es/ecma262/#sec-unary-operators>
    let inner_in = inner;
    cx.reset_scratch(mark);
    let dst = cx.alloc_scratch();
    cx.emit(
        op,
        [Operand::Register(dst), Operand::Register(inner_in)],
        span,
    );
    Ok(dst)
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

/// A result register distinct from `operand`: the opcode reads its operand
/// before writing, but the optimizing tier side-exits on an aliased result.
pub(crate) fn distinct_result_register(cx: &mut Compiler, operand: u16) -> u16 {
    let mut candidate = cx.alloc_scratch();
    while candidate == operand && !cx.register_overflow {
        candidate = cx.alloc_scratch();
    }
    candidate
}

/// Whether the value of an update expression is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateUse {
    /// The expression's value flows on.
    Value,
    /// The result is discarded or the prefix value can stay in its binding.
    InPlace,
}

pub(crate) fn compile_update(
    cx: &mut Compiler,
    u: &UpdateExpression<'_>,
    span: (u32, u32),
    use_: UpdateUse,
) -> Result<u16, CompileError> {
    let _ = span;
    let span = (u.span.start, u.span.end);
    let delta = match u.operator {
        UpdateOperator::Increment => 1,
        UpdateOperator::Decrement => -1,
    };
    // Resolve the reference once, before ToNumeric can run user code.
    if let SimpleAssignmentTarget::StaticMemberExpression(member) = &u.argument
        && is_invalid_assignment_target_member(member)
    {
        return compile_invalid_assignment_target(cx, &member.object, span);
    }
    let target = prepare_simple_target(
        cx,
        &u.argument,
        IdentifierUse::ReadModifyWrite,
        Some(u.span.end),
        span,
    )?;
    if let PreparedAssignmentTarget::Identifier(id) = &target
        && id.with_ref.is_none()
        && let Some(reg) = cx.plain_register_binding(&id.reference)
    {
        return Ok(update_register_binding(
            cx, id, reg, u.prefix, delta, use_, span,
        ));
    }
    let old = load_prepared_target(cx, &target, span);

    // §13.4.2.1 / §13.4.3.1 — the new value is ToNumeric(old) ± 1 in the
    // operand's own numeric type, and `Increment` runs that ToNumeric
    // itself. Only a postfix update whose value is read keeps
    // ToNumeric(old) as a value of its own.
    let postfix_value = (!u.prefix && use_ == UpdateUse::Value).then(|| {
        let cur = cx.alloc_scratch();
        cx.emit(
            Op::ToNumeric,
            [Operand::Register(cur), Operand::Register(old)],
            span,
        );
        cur
    });
    let next = cx.alloc_scratch();
    cx.emit(
        Op::Increment,
        [
            Operand::Register(next),
            Operand::Register(postfix_value.unwrap_or(old)),
            Operand::Imm32(delta),
        ],
        span,
    );
    assign_prepared_target(cx, target, next, span);
    // §13.4.2.1 / 13.4.3.1 — postfix returns the pre-update value
    // (after ToNumeric); prefix returns the new value.
    Ok(postfix_value.unwrap_or(next))
}

/// Update of a mutable own binding held in frame register `reg`, rewritten
/// in place.
///
/// Snapshot a prefix result only when the caller requires a stable value.
fn update_register_binding(
    cx: &mut Compiler,
    target: &PreparedIdentifierTarget,
    reg: u16,
    prefix: bool,
    delta: i32,
    use_: UpdateUse,
    span: (u32, u32),
) -> u16 {
    let increment = |cx: &mut Compiler, src: u16| {
        cx.emit(
            Op::Increment,
            [
                Operand::Register(reg),
                Operand::Register(src),
                Operand::Imm32(delta),
            ],
            span,
        );
        cx.emit_assignment_mirror(&target.name, &target.reference, reg, span);
    };
    match (use_, prefix) {
        (UpdateUse::InPlace, _) => {
            increment(cx, reg);
            reg
        }
        (UpdateUse::Value, true) => {
            increment(cx, reg);
            let value = cx.alloc_scratch();
            cx.emit_move(value, reg, span);
            value
        }
        (UpdateUse::Value, false) => {
            let value = cx.alloc_scratch();
            cx.emit(
                Op::ToNumeric,
                [Operand::Register(value), Operand::Register(reg)],
                span,
            );
            increment(cx, value);
            value
        }
    }
}
