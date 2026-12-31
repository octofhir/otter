//! Short-circuit regions for optional member access and calls.
//!
//! # Contents
//! - [compile_chain] joins nullish branches at the syntactic chain boundary.
//! - [compile_chain_object] evaluates a base inside the current region.
//!
//! # Invariants
//! - Each link uses the ordinary call or member emitter. A nested chain
//!   finishes before evaluating the next enclosing operation.
//! - A skipped delete succeeds. A skipped read or call yields undefined.
//!
//! # See also
//! - [crate::expr::member] and [crate::calls] place guards before effects.

use crate::expr::member::{MemberUse, compile_member};
use crate::*;
use oxc_ast::ast::{ChainElement, ChainExpression};
use oxc_span::GetSpan;

pub(crate) fn compile_chain(
    cx: &mut Compiler,
    chain: &ChainExpression<'_>,
    usage: MemberUse,
) -> Result<(u16, Option<u16>), CompileError> {
    let span = (chain.span.start, chain.span.end);
    let mut exits = Vec::new();
    // OXC represents a trailing TS non-null assertion inside the chain.
    // Erase it without closing this region or losing a method receiver.
    enum Link<'a, 'ast> {
        Call(&'a oxc_ast::ast::CallExpression<'ast>),
        Member(&'a oxc_ast::ast::MemberExpression<'ast>),
    }
    let link = match &chain.expression {
        ChainElement::CallExpression(call) => Link::Call(call),
        ChainElement::TSNonNullExpression(assertion) => match unwrap_ts_expr(&assertion.expression)
        {
            Expression::ChainExpression(inner) => return compile_chain(cx, inner, usage),
            Expression::CallExpression(call) => Link::Call(call),
            expr if expr.is_member_expression() => Link::Member(expr.to_member_expression()),
            _ => {
                return Err(CompileError::Unsupported {
                    node: "optional chain element".into(),
                    span,
                });
            }
        },
        member => Link::Member(member.to_member_expression()),
    };
    let (value, receiver) = match link {
        Link::Member(member) => compile_member(cx, member, usage, Some(&mut exits))?,
        Link::Call(call) => (compile_call(cx, call, false, Some(&mut exits))?, None),
    };
    let delete_call = usage == MemberUse::Delete && matches!(link, Link::Call(_));
    // A call has no reference to delete. Both paths return true.
    if delete_call || !exits.is_empty() {
        let join = (!delete_call).then(|| cx.emit_branch_placeholder(Op::Jump, None, span));
        for pc in exits {
            cx.patch_branch_to_here(pc);
        }
        if usage == MemberUse::Delete {
            cx.emit_boolean(value, true, span);
        } else {
            cx.emit(Op::LoadUndefined, [Operand::Register(value)], span);
        }
        if let Some(join) = join {
            cx.patch_branch_to_here(join);
        }
    }
    Ok((value, receiver))
}

pub(crate) fn compile_chain_object(
    cx: &mut Compiler,
    expr: &Expression<'_>,
    exits: &mut Vec<u32>,
) -> Result<u16, CompileError> {
    let expr = unwrap_ts_expr(expr);
    if let Some(member) = expr.as_member_expression() {
        return compile_member(cx, member, MemberUse::Read, Some(exits)).map(|r| r.0);
    }
    if let Expression::CallExpression(call) = expr {
        return compile_call(cx, call, false, Some(exits));
    }
    let span = expr.span();
    compile_expr(cx, expr, (span.start, span.end))
}
