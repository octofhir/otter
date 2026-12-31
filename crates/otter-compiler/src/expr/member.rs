//! Evaluate ordinary property references for reads, calls, deletes and writes.
//!
//! # Contents
//! - [MemberReference] saves a base and key through the operation using them.
//! - [compile_member] lowers a read, a callee or a delete, including super.
//!
//! # Invariants
//! - A nullish guard precedes the key and any private brand check.
//! - Computed keys stay as values until the VM performs the property operation.
//! - A callee keeps the original receiver through argument evaluation. A
//!   pattern target must survive arbitrary extraction and always takes a copy.
//!
//! # See also
//! - [crate::chain] owns short-circuit exits, [crate::assignment] owns PutValue.

use super::compile_operand;
use crate::*;
use oxc_ast::ast::MemberExpression;
use oxc_span::GetSpan;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberUse {
    Read,
    Callee(u32),
    Delete,
}

impl MemberReference {
    /// An absent end means the reference outlives the current expression.
    pub(crate) fn prepare(
        cx: &mut Compiler,
        member: &MemberExpression<'_>,
        until: Option<u32>,
        exits: Option<&mut Vec<u32>>,
        span: (u32, u32),
    ) -> Result<Self, CompileError> {
        let operand = |cx: &mut Compiler, expr: &Expression<'_>| match until {
            Some(end) => compile_operand(cx, expr, Some(end), span),
            None => compile_expr(cx, expr, span),
        };
        let object = member.object();
        let base = if let Some(exits) = exits {
            let base = crate::chain::compile_chain_object(cx, object, exits)?;
            if member.optional() {
                exits.push(cx.emit_branch_placeholder(Op::JumpIfNullish, Some(base), span));
            }
            base
        } else {
            operand(cx, object)?
        };
        Ok(match member {
            MemberExpression::StaticMemberExpression(m) => {
                Self::Named(base, cx.intern_string_constant(m.property.name.as_str()))
            }
            MemberExpression::ComputedMemberExpression(m) => {
                Self::Computed(base, operand(cx, &m.expression)?)
            }
            MemberExpression::PrivateFieldExpression(m) => Self::Private(
                base,
                crate::class::load_private_key(cx, Some(base), m.field.name.as_str(), span)?,
            ),
        })
    }
}

pub(crate) fn compile_member(
    cx: &mut Compiler,
    member: &MemberExpression<'_>,
    usage: MemberUse,
    exits: Option<&mut Vec<u32>>,
) -> Result<(u16, Option<u16>), CompileError> {
    use MemberExpression::*;
    let source = member.span();
    let span = (source.start, source.end);
    let callee = matches!(usage, MemberUse::Callee(_));
    if matches!(member.object(), Expression::Super(_)) {
        if usage == MemberUse::Delete {
            // GetThisBinding precedes the key. Deletion throws before ToPropertyKey.
            let this = cx.alloc_scratch();
            cx.emit_load_this(this, span);
            if let ComputedMemberExpression(m) = member {
                compile_expr(cx, &m.expression, span)?;
            }
            return Ok((
                cx.emit_throw_error(
                    otter_bytecode::ErrorKind::ReferenceError,
                    "Cannot delete a super property",
                    span,
                ),
                None,
            ));
        }
        return match member {
            StaticMemberExpression(m) => {
                let value = compile_super_member_load(cx, m.property.name.as_str(), span)?;
                let receiver = callee.then(|| {
                    let reg = cx.alloc_scratch();
                    cx.emit_load_this(reg, span);
                    reg
                });
                Ok((value, receiver))
            }
            ComputedMemberExpression(m) => {
                let (value, receiver) = compile_super_element(cx, &m.expression, span)?;
                Ok((value, callee.then_some(receiver)))
            }
            PrivateFieldExpression(_) => Err(CompileError::Unsupported {
                node: "private super member".into(),
                span,
            }),
        };
    }
    let mark = cx.scratch;
    let end = match usage {
        MemberUse::Callee(end) => end,
        MemberUse::Read | MemberUse::Delete => span.1,
    };
    let reference = MemberReference::prepare(cx, member, Some(end), exits, span)?;
    if !callee {
        cx.reset_scratch(mark);
    }
    let dst = cx.alloc_scratch();
    if usage == MemberUse::Delete {
        reference.delete(cx, dst, span)?;
        return Ok((dst, None));
    }
    if matches!(reference, MemberReference::Named(..)) {
        crate::type_hints::mark_class_receiver(cx, member.object());
    }
    let receiver = reference.load(cx, dst, span);
    Ok((dst, callee.then_some(receiver)))
}
