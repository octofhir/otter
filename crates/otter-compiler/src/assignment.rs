//! Assignment target lowering for identifiers, members, and patterns.
//!
//! # Contents
//! - plain and compound assignment
//! - logical assignment with a single evaluation of the target reference
//! - pattern assignments pass their source to [Pattern] once
//! - [PreparedAssignmentTarget] owns the reference through GetValue and PutValue
//! - [PreparedAssignmentTarget::commit] snapshots a live local only when needed
//!
//! # Invariants
//! - Assignment leaves use checked PutValue; declaration leaves initialize.
//! - Identifier assignment saves the selected with/eval/global reference
//!   before value extraction or a default initializer can change its base.
//! - GetValue and PutValue share the selected environment and name constant.
//!
//! # See also
//! - `identifier_reference`, `destructuring` and `expr`

use crate::expr::{ResultUse, compile_operand};
use crate::identifier_reference::{IdentifierReference, IdentifierUse};
use crate::*;
use oxc_span::GetSpan;

pub(crate) enum PreparedAssignmentTarget<'a> {
    Identifier(IdentifierReference<'a>),
    Member(MemberReference),
}

pub(crate) fn compile_assignment(
    cx: &mut Compiler,
    a: &oxc_ast::ast::AssignmentExpression<'_>,
    result: ResultUse,
) -> Result<u16, CompileError> {
    let span = (a.span.start, a.span.end);
    let Some(left) = a.left.as_simple_assignment_target() else {
        let value = compile_expr(cx, &a.right, span)?;
        Pattern::assignment(&a.left).bind_value(cx, value, span)?;
        return Ok(value);
    };
    if let SimpleAssignmentTarget::StaticMemberExpression(member) = left
        && is_invalid_assignment_target_member(member)
        && !a.operator.is_logical()
    {
        return compile_invalid_assignment_target(cx, &member.object, span);
    }
    let usage = if a.operator == AssignmentOperator::Assign {
        IdentifierUse::Assignment
    } else {
        IdentifierUse::ReadModifyWrite
    };
    let target = PreparedAssignmentTarget::prepare(cx, left, usage, Some(a.span.end), span)?;
    // Parenthesized identifiers are excluded from NamedEvaluation.
    let inferred = match left {
        SimpleAssignmentTarget::AssignmentTargetIdentifier(id) if id.span.start == a.span.start => {
            Some(id.name.as_str())
        }
        _ => None,
    };
    let compound = a
        .operator
        .to_binary_operator()
        .map(crate::expr::binary_opcode);
    let rhs = a.right.span();
    // A compound operation commits once after evaluating both inputs.
    // A plain expression can write an intermediate result, visible to an
    // exception handler or to a later read in its own right operand.
    let direct = target.identifier().and_then(|id| {
        let reg = id.register(cx)?;
        let safe = if compound.is_some() {
            !cx.capture.may_write(id.name, rhs.start, rhs.end)
        } else {
            a.operator == AssignmentOperator::Assign
                && inferred.is_some()
                && !cx.in_protected_range()
                && !cx
                    .capture
                    .references_in_range(id.name, (rhs.start, rhs.end))
        };
        safe.then_some(reg)
    });
    let logical = a.operator.to_logical_operator();
    let mut skip = None;
    let value = if let Some(operator) = logical {
        let current = target.load(cx, span);
        skip = Some(crate::expr::emit_short_circuit(cx, operator, current, span));
        crate::expr::compile_expr_to(cx, &a.right, inferred, Some(current), span)?
    } else if let Some(op) = compound {
        let current = direct.unwrap_or_else(|| target.load(cx, span));
        crate::expr::compile_binary_rhs(cx, op, current, &a.right, direct, span)?
    } else if matches!(result, ResultUse::Discard) && inferred.is_none() {
        compile_operand(cx, &a.right, None, span)?
    } else {
        crate::expr::compile_expr_to(cx, &a.right, inferred, direct, span)?
    };
    if let SimpleAssignmentTarget::StaticMemberExpression(member) = left
        && let PreparedAssignmentTarget::Member(reference) = &target
        && reference.is_named_property()
    {
        crate::type_hints::mark_class_receiver(cx, &member.object);
    }
    let value = target.commit(cx, value, direct, result, span);
    if let Some(skip) = skip {
        cx.patch_branch_to_here(skip);
    }
    Ok(value)
}

impl<'a> PreparedAssignmentTarget<'a> {
    pub(crate) fn identifier(&self) -> Option<&IdentifierReference<'a>> {
        match self {
            Self::Identifier(id) => Some(id),
            Self::Member(_) => None,
        }
    }

    /// Prepare a reference once. A pattern target survives an extraction of
    /// unknown extent, so only an explicit operand range permits borrowing.
    pub(crate) fn prepare(
        cx: &mut Compiler,
        target: &'a SimpleAssignmentTarget<'_>,
        usage: IdentifierUse,
        until: Option<u32>,
        span: (u32, u32),
    ) -> Result<Self, CompileError> {
        match target {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                let name = id.name.as_str();
                let target = IdentifierReference::prepare(cx, name, usage, span)?;
                Ok(PreparedAssignmentTarget::Identifier(target))
            }
            SimpleAssignmentTarget::StaticMemberExpression(m)
                if is_invalid_assignment_target_member(m) =>
            {
                Err(CompileError::Unsupported {
                    node: "SyntaxError: Invalid destructuring assignment target".to_string(),
                    span,
                })
            }
            member if member.is_member_expression() => {
                MemberReference::prepare(cx, member.to_member_expression(), until, None, span)
                    .map(PreparedAssignmentTarget::Member)
            }
            other => Err(CompileError::Unsupported {
                node: format!("AssignmentTarget ({other:?})"),
                span,
            }),
        }
    }

    pub(crate) fn load(&self, cx: &mut Compiler, span: (u32, u32)) -> u16 {
        let dst = cx.alloc_scratch();
        match self {
            Self::Identifier(id) => id.load(cx, dst, false, span),
            Self::Member(reference) => {
                reference.load(cx, dst, span);
            }
        }
        dst
    }

    pub(crate) fn store(self, cx: &mut Compiler, value: u16, span: (u32, u32)) {
        match self {
            Self::Identifier(id) => id.store(cx, value, span),
            Self::Member(member) => member.store(cx, value, span),
        }
    }

    /// A direct write has already updated its checked mutable register.
    /// Mirror it once. Preserve the result if a later operand can overwrite
    /// the binding before its consumer reads the value.
    pub(crate) fn commit(
        self,
        cx: &mut Compiler,
        value: u16,
        direct: Option<u16>,
        result: ResultUse,
        span: (u32, u32),
    ) -> u16 {
        if let Some(reg) = direct {
            let id = self.identifier().expect("direct register binding");
            debug_assert_eq!(reg, value);
            id.mirror(cx, reg, span);
            if !result.can_borrow(cx, id.name, span.1) {
                let dst = result.destination().unwrap_or_else(|| cx.alloc_scratch());
                cx.emit_move(dst, reg, span);
                return dst;
            }
        } else {
            self.store(cx, value, span);
        }
        value
    }
}

/// §13.15.1 web-compat — a sloppy CallExpression assignment target
/// (rewritten by the parser retry to a member store on
/// [`otter_syntax::INVALID_ASSIGNMENT_TARGET_PROPERTY`]): evaluate the
/// call for its side effects, then throw ReferenceError before any RHS
/// or old-value work. Strict code keeps the early SyntaxError.
pub(crate) fn compile_invalid_assignment_target(
    cx: &mut Compiler,
    object: &Expression<'_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    if cx.is_strict {
        return Err(CompileError::Unsupported {
            node: "SyntaxError: Invalid left-hand side in assignment".to_string(),
            span,
        });
    }
    let _ = compile_expr(cx, object, span)?;
    Ok(cx.emit_throw_error(
        otter_bytecode::ErrorKind::ReferenceError,
        "Invalid left-hand side in assignment",
        span,
    ))
}

/// `true` when a static-member assignment target is the parser's
/// rewritten web-compat call-target form.
pub(crate) fn is_invalid_assignment_target_member(
    member: &oxc_ast::ast::StaticMemberExpression<'_>,
) -> bool {
    member.property.name.as_str() == otter_syntax::INVALID_ASSIGNMENT_TARGET_PROPERTY
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_assignment_branches_on_the_loaded_value() {
        for (operator, branch) in [
            ("&&=", Op::JumpIfFalse),
            ("||=", Op::JumpIfTrue),
            ("??=", Op::JumpIfNullish),
        ] {
            let source = format!("function f(o) {{ return o.x {operator} 7; }}");
            let module =
                compile_script_source(&source, SyntaxSourceKind::JavaScript, "test.js").unwrap();
            crate::context_tests::assert_verified(&module);
            let f = module.functions.iter().find(|f| f.name == "f").unwrap();
            let ops: Vec<_> = f.code.iter().map(|instr| instr.op).collect();
            let load = ops.iter().position(|op| *op == Op::LoadProperty).unwrap();
            assert_eq!(ops[load + 1], branch, "{ops:?}");
            assert_eq!(
                f.code.operand(&f.code[load], 0),
                f.code.operand(&f.code[load + 1], 1)
            );
            assert!(!ops[load..].contains(&Op::Move), "{ops:?}");
        }
    }
}
