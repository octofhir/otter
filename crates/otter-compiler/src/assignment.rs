//! Assignment target lowering for identifiers, members, and patterns.
//!
//! # Contents
//! - plain and compound assignment
//! - logical assignment with a single evaluation of the target reference
//! - array and object pattern assignment using shared destructuring keys
//! - one reference for get and put across updates and assignments
//!
//! # Invariants
//! - Assignment leaves use checked PutValue; declaration leaves initialize.
//! - Identifier assignment saves the selected with/eval/global reference
//!   before value extraction or a default initializer can change its base.
//! - §13.15.2 — when a sloppy direct eval's extension may intercept an
//!   identifier target, its reference is resolved (`ResolveLookupRef`)
//!   before the right-hand side runs and stored through (`StoreRef`) after.
//!
//! # See also
//! - `destructuring` and `expr`

use crate::assignment_reference::{
    IdentifierUse, PreparedIdentifierTarget, load_prepared_identifier, prepare_identifier_target,
    store_prepared_identifier,
};
use crate::expr::compile_operand;
use crate::*;
use oxc_span::GetSpan;

pub(crate) enum PreparedAssignmentTarget {
    Identifier(PreparedIdentifierTarget),
    Member(MemberReference),
    // `super.X` / `super[K]` targets: the home object and (for computed)
    // the key are evaluated during the prepare phase so destructuring
    // order-of-operations matches §13.15.5; the store runs through the
    // receiver via `SetSuperProperty` / `SetSuperElement`.
    SuperProperty {
        home_reg: u16,
        base_reg: u16,
        name_idx: u32,
    },
    SuperElement {
        home_reg: u16,
        base_reg: u16,
        idx_reg: u16,
    },
}

/// Whether the value of an assignment expression is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssignUse {
    /// The expression's value flows on.
    Value,
    /// Only the store happens.
    Discarded,
}

pub(crate) fn compile_assignment(
    cx: &mut Compiler,
    a: &oxc_ast::ast::AssignmentExpression<'_>,
) -> Result<u16, CompileError> {
    compile_assignment_with(cx, a, AssignUse::Value)
}

pub(crate) fn compile_assignment_with(
    cx: &mut Compiler,
    a: &oxc_ast::ast::AssignmentExpression<'_>,
    use_: AssignUse,
) -> Result<u16, CompileError> {
    let span = (a.span.start, a.span.end);
    let Some(left) = a.left.as_simple_assignment_target() else {
        let value = compile_expr(cx, &a.right, span)?;
        assign_to_target(cx, &a.left, value, span)?;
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
    let target = prepare_simple_target(cx, left, usage, Some(a.span.end), span)?;
    let direct_identifier = matches!(left, SimpleAssignmentTarget::AssignmentTargetIdentifier(id) if id.span.start == a.span.start);
    let compound_op = compound_assign_op(a.operator);
    let rhs_span = a.right.span();
    // A mutable own binding held in a register, which nothing but this
    // expression can name: no closure captures it and no eval reaches it,
    // so when the right-hand side does not mention it either, the result is
    // computed straight into the binding. A compound operator writes it once,
    // last; a plain right-hand side may write the destination before it
    // completes (`a || f()`), which only a handler of this frame could
    // observe.
    if let PreparedAssignmentTarget::Identifier(target) = &target
        && target.with_ref.is_none()
        && !a.operator.is_logical()
        && (compound_op.is_some() || (direct_identifier && !cx.in_protected_range()))
        && let Some(reg) = cx.plain_register_binding(&target.reference)
        && if compound_op.is_some() {
            !cx.capture
                .may_write(&target.name, rhs_span.start, rhs_span.end)
        } else {
            !cx.capture
                .references_in_range(&target.name, (rhs_span.start, rhs_span.end))
        }
    {
        match compound_op {
            None => {
                crate::expr::compile_expr_to(cx, &a.right, Some(&target.name), Some(reg), span)?;
            }
            Some(op) => {
                // The operator reads both operands before it writes, and
                // nothing runs between the right-hand side and it: a name
                // held in its own frame slot is read in place.
                let rhs = compile_operand(cx, &a.right, None, span)?;
                cx.emit(
                    op,
                    [
                        Operand::Register(reg),
                        Operand::Register(reg),
                        Operand::Register(rhs),
                    ],
                    span,
                );
            }
        }
        cx.emit_assignment_mirror(&target.name, &target.reference, reg, span);
        // A read result is a fresh register: a sibling operand the caller
        // evaluates later may reassign the binding.
        return Ok(match use_ {
            AssignUse::Discarded => reg,
            AssignUse::Value => {
                let value = cx.alloc_scratch();
                cx.emit_move(value, reg, span);
                value
            }
        });
    }
    // A parenthesized identifier is not a NamedEvaluation target.
    let inferred = match &target {
        PreparedAssignmentTarget::Identifier(id) if direct_identifier => Some(id.name.as_str()),
        _ => None,
    };
    let logical = match a.operator {
        AssignmentOperator::LogicalAnd => Some(LogicalOperator::And),
        AssignmentOperator::LogicalOr => Some(LogicalOperator::Or),
        AssignmentOperator::LogicalNullish => Some(LogicalOperator::Coalesce),
        _ => None,
    };
    let mut skip = None;
    let value = if let Some(operator) = logical {
        let current = load_prepared_target(cx, &target, span);
        skip = Some(crate::expr::emit_short_circuit(cx, operator, current, span));
        crate::expr::compile_expr_to(cx, &a.right, inferred, Some(current), span)?
    } else if let Some(op) = compound_op {
        let current = load_prepared_target(cx, &target, span);
        let rhs = compile_operand(cx, &a.right, None, span)?;
        let result = cx.alloc_scratch();
        cx.emit(
            op,
            [
                Operand::Register(result),
                Operand::Register(current),
                Operand::Register(rhs),
            ],
            span,
        );
        result
    } else if use_ == AssignUse::Discarded && inferred.is_none() {
        compile_operand(cx, &a.right, None, span)?
    } else {
        crate::expr::compile_expr_to(cx, &a.right, inferred, None, span)?
    };
    if let SimpleAssignmentTarget::StaticMemberExpression(member) = left
        && matches!(target, PreparedAssignmentTarget::Member(_))
    {
        crate::type_hints::mark_class_receiver(cx, &member.object);
    }
    assign_prepared_target(cx, target, value, span);
    if let Some(skip) = skip {
        cx.patch_branch_to_here(skip);
    }
    Ok(value)
}

/// A loop or a top-level destructuring assignment already has its source.
pub(crate) fn assign_to_target(
    cx: &mut Compiler,
    target: &AssignmentTarget<'_>,
    value: u16,
    span: (u32, u32),
) -> Result<(), CompileError> {
    assign_extracted(cx, target, None, span, |_| value)
}

/// Prepare a simple target before extraction. A nested pattern starts after
/// extraction and any default have produced its input.
fn assign_extracted(
    cx: &mut Compiler,
    target: &AssignmentTarget<'_>,
    default: Option<&Expression<'_>>,
    span: (u32, u32),
    read: impl FnOnce(&mut Compiler) -> u16,
) -> Result<(), CompileError> {
    let prepared = target
        .as_simple_assignment_target()
        .map(|simple| prepare_simple_target(cx, simple, IdentifierUse::Assignment, None, span))
        .transpose()?;
    let value = read(cx);
    if let Some(init) = default {
        let inferred = match &prepared {
            Some(PreparedAssignmentTarget::Identifier(id)) => Some(id.name.as_str()),
            _ => None,
        };
        apply_default_into_with_name(cx, value, init, inferred, span)?;
    }
    match target {
        AssignmentTarget::ArrayAssignmentTarget(array) => {
            assign_array_pattern(cx, array, value, span)
        }
        AssignmentTarget::ObjectAssignmentTarget(object) => {
            assign_object_pattern(cx, object, value, span)
        }
        _ => {
            assign_prepared_target(cx, prepared.expect("simple target"), value, span);
            Ok(())
        }
    }
}

/// Prepare a reference once. A pattern target survives an extraction of
/// unknown extent, so only an explicit operand range permits borrowing.
pub(crate) fn prepare_simple_target(
    cx: &mut Compiler,
    target: &SimpleAssignmentTarget<'_>,
    usage: IdentifierUse,
    until: Option<u32>,
    span: (u32, u32),
) -> Result<PreparedAssignmentTarget, CompileError> {
    match target {
        SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
            let name = id.name.as_str().to_string();
            let target = prepare_identifier_target(cx, name, usage, span)?;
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
        SimpleAssignmentTarget::StaticMemberExpression(m)
            if matches!(m.object, Expression::Super(_)) =>
        {
            let this_guard = cx.alloc_scratch();
            cx.emit_load_this(this_guard, span);
            let (home_reg, base_reg) = crate::class::emit_super_base(cx, span)?;
            let name_idx = cx.intern_string_constant(m.property.name.as_str());
            Ok(PreparedAssignmentTarget::SuperProperty {
                home_reg,
                base_reg,
                name_idx,
            })
        }
        SimpleAssignmentTarget::ComputedMemberExpression(m)
            if matches!(m.object, Expression::Super(_)) =>
        {
            let this_guard = cx.alloc_scratch();
            cx.emit_load_this(this_guard, span);
            let idx_reg = match until {
                Some(end) => compile_operand(cx, &m.expression, Some(end), span)?,
                None => compile_expr(cx, &m.expression, span)?,
            };
            let (home_reg, base_reg) = crate::class::emit_super_base(cx, span)?;
            Ok(PreparedAssignmentTarget::SuperElement {
                home_reg,
                base_reg,
                idx_reg,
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

/// GetValue uses the receiver and key retained for PutValue. Super reads
/// take the home object and stores use its captured prototype.
pub(crate) fn load_prepared_target(
    cx: &mut Compiler,
    target: &PreparedAssignmentTarget,
    span: (u32, u32),
) -> u16 {
    use PreparedAssignmentTarget::*;
    let dst = cx.alloc_scratch();
    let (op, base, key) = match target {
        Identifier(id) => {
            load_prepared_identifier(cx, id, dst, span);
            return dst;
        }
        Member(reference) => {
            reference.load(cx, dst, span);
            return dst;
        }
        SuperProperty {
            home_reg, name_idx, ..
        } => (
            Op::LoadSuperProperty,
            *home_reg,
            Operand::ConstIndex(*name_idx),
        ),
        SuperElement {
            home_reg, idx_reg, ..
        } => (Op::LoadSuperElement, *home_reg, Operand::Register(*idx_reg)),
    };
    cx.emit(
        op,
        [Operand::Register(dst), Operand::Register(base), key],
        span,
    );
    dst
}

pub(crate) fn assign_prepared_target(
    cx: &mut Compiler,
    target: PreparedAssignmentTarget,
    value_reg: u16,
    span: (u32, u32),
) {
    match target {
        PreparedAssignmentTarget::Identifier(target) => {
            store_prepared_identifier(cx, target, value_reg, span);
        }
        PreparedAssignmentTarget::Member(reference) => reference.store(cx, value_reg, span),
        PreparedAssignmentTarget::SuperProperty {
            base_reg, name_idx, ..
        } => {
            cx.emit(
                Op::SetSuperProperty,
                [
                    Operand::Register(base_reg),
                    Operand::ConstIndex(name_idx),
                    Operand::Register(value_reg),
                ],
                span,
            );
        }
        PreparedAssignmentTarget::SuperElement {
            base_reg, idx_reg, ..
        } => {
            cx.emit(
                Op::SetSuperElement,
                [
                    Operand::Register(base_reg),
                    Operand::Register(idx_reg),
                    Operand::Register(value_reg),
                ],
                span,
            );
        }
    }
}

fn assign_element(
    cx: &mut Compiler,
    target: &oxc_ast::ast::AssignmentTargetMaybeDefault<'_>,
    span: (u32, u32),
    read: impl FnOnce(&mut Compiler) -> u16,
) -> Result<(), CompileError> {
    use oxc_ast::ast::AssignmentTargetMaybeDefault;
    match target {
        AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
            assign_extracted(cx, &d.binding, Some(&d.init), span, read)
        }
        other => assign_extracted(
            cx,
            other.as_assignment_target().expect("non-default target"),
            None,
            span,
            read,
        ),
    }
}

fn assign_array_pattern(
    cx: &mut Compiler,
    arr: &oxc_ast::ast::ArrayAssignmentTarget<'_>,
    value: u16,
    span: (u32, u32),
) -> Result<(), CompileError> {
    with_array_iterator(
        cx,
        value,
        &arr.elements,
        span,
        |cx, element, iterator, done| {
            assign_element(cx, element, span, |cx| {
                pattern_next(cx, iterator, done, span)
            })
        },
        |cx, iterator| {
            if let Some(rest) = &arr.rest {
                assign_extracted(cx, &rest.target, None, span, |cx| {
                    collect_array_rest(cx, iterator, span)
                })?;
            }
            Ok(arr.rest.is_some())
        },
    )
}

/// Apply `value_reg` to an `ObjectAssignmentTarget`.
fn assign_object_pattern(
    cx: &mut Compiler,
    obj: &oxc_ast::ast::ObjectAssignmentTarget<'_>,
    value_reg: u16,
    span: (u32, u32),
) -> Result<(), CompileError> {
    use crate::destructuring::{PatternKey, RestKeys};
    use oxc_ast::ast::AssignmentTargetProperty;
    emit_require_object_coercible(cx, value_reg, span);

    let mut rest_keys = RestKeys::new(obj.rest.is_some());
    for prop in &obj.properties {
        match prop {
            AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                let pspan = span;
                let name = p.binding.name.as_str();
                let target = prepare_identifier_target(
                    cx,
                    name.to_owned(),
                    IdentifierUse::Assignment,
                    pspan,
                )?;
                let val = cx.alloc_scratch();
                let key = PatternKey::Named(cx.intern_string_constant(name));
                rest_keys.read(cx, key, value_reg, val, pspan);
                // §13.15.5.5 — `{ x = anonymousFn }` applies
                // NamedEvaluation so the default function/class is named
                // after the bound identifier.
                if let Some(default) = &p.init {
                    apply_default_into_with_name(cx, val, default, Some(name), pspan)?;
                }
                store_prepared_identifier(cx, target, val, pspan);
            }
            AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                let pspan = span;
                // §13.15.5.3 AssignmentProperty — the PropertyName
                // (including ToPropertyKey on a computed key) evaluates
                // FIRST, then §13.15.5.6 step 1 evaluates the target
                // Reference (member bases, a derived-constructor `this`),
                // and only then does GetV read the source property.
                let key = PatternKey::prepare(cx, &p.name, p.computed, pspan)?;
                assign_element(cx, &p.binding, pspan, |cx| {
                    let value = cx.alloc_scratch();
                    rest_keys.read(cx, key, value_reg, value, pspan);
                    value
                })?;
            }
        }
    }
    if let Some(rest) = obj.rest.as_ref() {
        // §13.15.5 RestObjectAssignment — same shape as the
        // BindingPattern variant: the previously-extracted keys are
        // excluded inside the copy (§7.3.31), so a Proxy source never
        // sees a [[GetOwnProperty]] trap for them.
        assign_extracted(cx, &rest.target, None, span, |cx| {
            rest_keys.copy(cx, value_reg, span)
        })?;
    }
    Ok(())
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

/// Map a compound `AssignmentOperator` to the bytecode binop used
/// by `compile_assignment`. Returns `None` for plain `=` (which
/// skips the load-modify-store sequence) and short-circuit assignments.
pub(crate) fn compound_assign_op(op: AssignmentOperator) -> Option<Op> {
    Some(match op {
        AssignmentOperator::Assign => return None,
        AssignmentOperator::Addition => Op::Add,
        AssignmentOperator::Subtraction => Op::Sub,
        AssignmentOperator::Multiplication => Op::Mul,
        AssignmentOperator::Division => Op::Div,
        AssignmentOperator::Remainder => Op::Rem,
        AssignmentOperator::Exponential => Op::Pow,
        AssignmentOperator::ShiftLeft => Op::Shl,
        AssignmentOperator::ShiftRight => Op::Shr,
        AssignmentOperator::ShiftRightZeroFill => Op::Ushr,
        AssignmentOperator::BitwiseOR => Op::BitwiseOr,
        AssignmentOperator::BitwiseXOR => Op::BitwiseXor,
        AssignmentOperator::BitwiseAnd => Op::BitwiseAnd,
        AssignmentOperator::LogicalOr
        | AssignmentOperator::LogicalAnd
        | AssignmentOperator::LogicalNullish => return None,
    })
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
