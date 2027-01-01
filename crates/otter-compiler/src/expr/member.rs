//! Evaluate property references for reads, calls, deletes and writes.
//!
//! # Contents
//! - [MemberReference] saves a base and key through the operation using them.
//! - [compile_member] lowers a read, a callee or a delete, including super.
//!
//! # Invariants
//! - GetThisBinding precedes a computed super key. Both accesses retain the
//!   same prototype and receiver even when the key or RHS runs JavaScript.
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
        let is_super = matches!(object, Expression::Super(_));
        let base = if is_super {
            let pair = cx.alloc_scratch_pair();
            cx.emit_load_this(pair.saturating_add(1), span);
            pair
        } else if let Some(exits) = exits {
            let base = crate::chain::compile_chain_object(cx, object, exits)?;
            if member.optional() {
                exits.push(cx.emit_branch_placeholder(Op::JumpIfNullish, Some(base), span));
            }
            base
        } else {
            operand(cx, object)?
        };
        let key = match member {
            MemberExpression::StaticMemberExpression(m) => {
                MemberKey::Named(cx.intern_string_constant(m.property.name.as_str()))
            }
            MemberExpression::ComputedMemberExpression(m) => {
                MemberKey::Computed(operand(cx, &m.expression)?)
            }
            MemberExpression::PrivateFieldExpression(m) => {
                if is_super {
                    return Err(CompileError::Unsupported {
                        node: "private super member".into(),
                        span,
                    });
                }
                let key =
                    crate::class::load_private_key(cx, Some(base), m.field.name.as_str(), span)?;
                return Ok(Self::Private(base, key));
            }
        };
        if is_super {
            crate::class::emit_super_base(cx, base, span)?;
            Ok(Self::Super(base, key))
        } else {
            Ok(Self::Public(base, key))
        }
    }
}

pub(crate) fn compile_member(
    cx: &mut Compiler,
    member: &MemberExpression<'_>,
    usage: MemberUse,
    exits: Option<&mut Vec<u32>>,
) -> Result<(u16, Option<u16>), CompileError> {
    let source = member.span();
    let span = (source.start, source.end);
    let callee = matches!(usage, MemberUse::Callee(_));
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
    if reference.is_named_property() {
        crate::type_hints::mark_class_receiver(cx, member.object());
    }
    let receiver = reference.load(cx, dst, span);
    Ok((dst, callee.then_some(receiver)))
}
