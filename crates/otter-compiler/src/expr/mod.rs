//! Expression-level bytecode lowering and numeric coercion helpers.
//!
//! # Contents
//! - [`compile_operand`] — read stable frame slots directly through their last use.
//! - [`compile_expr`] — main expression dispatch.
//! - [`compile_effect`] — lowering of an expression whose value is unused.
//! - [`emit_short_circuit`] — shared logical expression and assignment branches.
//! - [`branch_if_non_object`] — object checks for environments, literals and iterators.
//! - [`compile_condition`] — lowering of an expression only branched on.
//! - [`compile_expr_to`] — one dispatcher for temporaries, named evaluation and binding writes.
//! - [`compile_expr_as_property_key`] — property-key coercion for patterns.
//! - [`identifier`] — identifier expression lowering.
//! - [`literal`] — literal expression lowering.
//! - [`unary`] — unary and update expression lowering.
//! - [`binary`] — binary, logical, and private-in lowering.
//! - [`member`] — member and private-field access lowering.
//! - [`construct`] — `new` expression lowering.
//! - [`object_array`] — object and array literal lowering.
//! - [`async_ops`] — `await` and `yield` lowering.
//! - [`import_meta`] — `import.meta`, `new.target`, and dynamic import lowering.
//!
//! # Invariants
//! - Expression lowering writes its result to the requested destination register.
//! - Destination-aware lowering preserves operand snapshots; it changes only
//!   the final result location.
//! - A condition reads its expression only through ToBoolean, which runs no
//!   code, so `&&`, `||` and `!` there lower to jumps without materializing
//!   their values; every operand is still evaluated in source order exactly
//!   when the short-circuit rules say.
//!
//! # See also
//! - `statements`, `calls`, and `class`

mod async_ops;
mod binary;
pub(crate) use binary::integer_immediate;
pub(crate) mod construct;
pub(crate) mod identifier;
mod import_meta;
mod jsx;
pub(crate) mod literal;
pub(crate) mod member;
use member::{MemberUse, compile_member};
pub(crate) mod object_array;
mod unary;

use crate::*;

/// Branch on primitives without materializing typeof strings. A literal
/// prototype permits null, so only that case accepts typeof "object"
/// before the nullish check. After that check a typeof "undefined" value
/// can only be an Annex B [[IsHTMLDDA]] object.
pub(crate) fn branch_if_non_object(
    cx: &mut Compiler,
    value: u16,
    allow_null: bool,
    span: (u32, u32),
) -> [u32; 2] {
    use otter_bytecode::{TypeOfKind, TypeOfTest};
    let mark = cx.scratch;
    let result = cx.alloc_scratch();
    let test = |cx: &mut Compiler, kind| {
        cx.emit(
            Op::TestTypeOf,
            [
                Operand::Register(result),
                Operand::Register(value),
                Operand::Imm32(
                    TypeOfTest {
                        kind,
                        negate: false,
                    }
                    .encode(),
                ),
            ],
            span,
        );
    };
    let nullish =
        |cx: &mut Compiler| cx.emit_branch_placeholder(Op::JumpIfNullish, Some(value), span);
    let reject_null = (!allow_null).then(|| nullish(cx));
    test(cx, TypeOfKind::Object);
    let object = cx.emit_branch_placeholder(Op::JumpIfTrue, Some(result), span);
    let reject_nullish = reject_null.unwrap_or_else(|| nullish(cx));
    test(cx, TypeOfKind::Function);
    let callable = cx.emit_branch_placeholder(Op::JumpIfTrue, Some(result), span);
    test(cx, TypeOfKind::Undefined);
    let primitive = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(result), span);
    cx.patch_branch_to_here(object);
    cx.patch_branch_to_here(callable);
    cx.reset_scratch(mark);
    [reject_nullish, primitive]
}

pub(crate) fn borrowed_operand(cx: &Compiler, expr: &Expression<'_>) -> Option<u16> {
    borrowed_operand_before(cx, expr, None)
}

fn borrowed_operand_before(
    cx: &Compiler,
    expr: &Expression<'_>,
    until: Option<u32>,
) -> Option<u16> {
    match expr {
        Expression::ParenthesizedExpression(p) => borrowed_operand_before(cx, &p.expression, until),
        Expression::Identifier(id) => {
            let reg = identifier::borrowed_local_register(cx, id.name.as_str())?;
            until
                .is_none_or(|end| !cx.capture.may_write(&id.name, id.span.end, end))
                .then_some(reg)
        }
        _ => None,
    }
}

/// Read-only input consumed immediately (`None`) or after later operands
/// ending at `until`. A result that can change before use needs a snapshot.
pub(crate) fn compile_operand(
    cx: &mut Compiler,
    expr: &Expression<'_>,
    until: Option<u32>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    if let Some(reg) = borrowed_operand_before(cx, expr, until) {
        return Ok(reg);
    }
    if let Expression::UpdateExpression(u) = expr
        && u.prefix
        && let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &u.argument
        && until.is_none_or(|end| !cx.capture.may_write(&id.name, u.span.end, end))
    {
        return unary::compile_update(cx, u, span, unary::UpdateUse::InPlace);
    }
    compile_expr(cx, expr, span)
}

/// Branch to the RHS when the left operand does not determine the result.
pub(crate) fn emit_logical_rhs_branch(
    cx: &mut Compiler,
    operator: LogicalOperator,
    value: u16,
    span: (u32, u32),
) -> u32 {
    let op = match operator {
        LogicalOperator::And => Op::JumpIfTrue,
        LogicalOperator::Or => Op::JumpIfFalse,
        LogicalOperator::Coalesce => Op::JumpIfNullish,
    };
    cx.emit_branch_placeholder(op, Some(value), span)
}

/// Fall through to the RHS or jump to the end with the original value.
/// Conditional branches implement truthiness and nullish tests directly.
pub(crate) fn emit_short_circuit(
    cx: &mut Compiler,
    operator: LogicalOperator,
    value: u16,
    span: (u32, u32),
) -> u32 {
    match operator {
        LogicalOperator::And => cx.emit_branch_placeholder(Op::JumpIfFalse, Some(value), span),
        LogicalOperator::Or => cx.emit_branch_placeholder(Op::JumpIfTrue, Some(value), span),
        LogicalOperator::Coalesce => {
            let rhs = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(value), span);
            let skip = cx.emit_branch_placeholder(Op::Jump, None, span);
            cx.patch_branch_to_here(rhs);
            skip
        }
    }
}

/// Lower `expr` as a branch condition: every returned branch is taken when
/// `ToBoolean(expr)` is `jump_if`, and control falls through otherwise.
/// The caller patches the branches to their common target.
pub(crate) fn compile_condition(
    cx: &mut Compiler,
    expr: &Expression<'_>,
    jump_if: bool,
    enclosing_span: (u32, u32),
) -> Result<Vec<u32>, CompileError> {
    match unwrap_ts_expr(expr) {
        Expression::ParenthesizedExpression(p) => {
            compile_condition(cx, &p.expression, jump_if, (p.span.start, p.span.end))
        }
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
            compile_condition(cx, &u.argument, !jump_if, (u.span.start, u.span.end))
        }
        Expression::SequenceExpression(s) => {
            let span = (s.span.start, s.span.end);
            let Some((last, effects)) = s.expressions.split_last() else {
                return Ok(Vec::new());
            };
            for expr in effects {
                compile_effect(cx, expr, span)?;
            }
            compile_condition(cx, last, jump_if, span)
        }
        Expression::LogicalExpression(l) if l.operator != LogicalOperator::Coalesce => {
            let span = (l.span.start, l.span.end);
            // The operator's short-circuit outcome: `&&` stops on a falsy
            // left operand, `||` on a truthy one, and either way the whole
            // expression takes the left operand's truthiness.
            let short_circuit = l.operator == LogicalOperator::Or;
            if short_circuit == jump_if {
                let mut jumps = compile_condition(cx, &l.left, jump_if, span)?;
                jumps.extend(compile_condition(cx, &l.right, jump_if, span)?);
                Ok(jumps)
            } else {
                let skip = compile_condition(cx, &l.left, short_circuit, span)?;
                let jumps = compile_condition(cx, &l.right, jump_if, span)?;
                for branch in skip {
                    cx.patch_branch_to_here(branch);
                }
                Ok(jumps)
            }
        }
        expr => {
            // The branch reads the value at once: a name held in its own
            // frame slot is tested in place.
            let value = compile_operand(cx, expr, None, enclosing_span)?;
            let op = if jump_if {
                Op::JumpIfTrue
            } else {
                Op::JumpIfFalse
            };
            Ok(vec![cx.emit_branch_placeholder(
                op,
                Some(value),
                enclosing_span,
            )])
        }
    }
}

/// Evaluate `expr` for its effects alone: nothing reads its value.
pub(crate) fn compile_effect(
    cx: &mut Compiler,
    expr: &Expression<'_>,
    enclosing_span: (u32, u32),
) -> Result<(), CompileError> {
    match unwrap_ts_expr(expr) {
        Expression::UpdateExpression(u) => {
            unary::compile_update(cx, u, enclosing_span, unary::UpdateUse::InPlace)?;
        }
        Expression::AssignmentExpression(a) => {
            crate::assignment::compile_assignment_with(
                cx,
                a,
                crate::assignment::AssignUse::Discarded,
            )?;
        }
        Expression::SequenceExpression(s) => {
            let span = (s.span.start, s.span.end);
            for expr in &s.expressions {
                compile_effect(cx, expr, span)?;
            }
        }
        expr => {
            compile_expr(cx, expr, enclosing_span)?;
        }
    }
    Ok(())
}

pub(crate) fn compile_expr(
    cx: &mut Compiler,
    expr: &Expression<'_>,
    enclosing_span: (u32, u32),
) -> Result<u16, CompileError> {
    compile_expr_to(cx, expr, None, None, enclosing_span)
}

/// NamedEvaluation applies through parentheses, never through a sequence
/// or the arms of a conditional expression.
pub(crate) fn compile_expr_with_inferred_name(
    cx: &mut Compiler,
    expr: &Expression<'_>,
    name: &str,
    enclosing_span: (u32, u32),
) -> Result<u16, CompileError> {
    compile_expr_to(cx, expr, Some(name), None, enclosing_span)
}

/// A supplied register is live until the expression succeeds. Families
/// that require internal temporaries place only their final write there.
pub(crate) fn compile_expr_to(
    cx: &mut Compiler,
    expr: &Expression<'_>,
    inferred_name: Option<&str>,
    destination: Option<u16>,
    enclosing_span: (u32, u32),
) -> Result<u16, CompileError> {
    let expr = unwrap_ts_expr(expr);
    let result = match expr {
        Expression::NullLiteral(lit) => {
            let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
            cx.emit(
                Op::LoadPrimitive,
                otter_bytecode::PrimitiveLiteral::Null.operands(dst),
                (lit.span.start, lit.span.end),
            );
            Ok(dst)
        }

        Expression::ThisExpression(t) => {
            let span = (t.span.start, t.span.end);
            let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
            cx.emit_load_this(dst, span);
            Ok(dst)
        }

        Expression::Super(s) => {
            // Bare `super` standalone is a SyntaxError in real JS;
            // the grammar only accepts it as a call target or as
            // the object of a member expression. We surface a
            // friendly compile-time diagnostic so the rejection
            // happens at the right layer.
            Err(CompileError::Unsupported {
                node: "Super: bare `super` outside call or member expression".to_string(),
                span: (s.span.start, s.span.end),
            })
        }

        Expression::Identifier(id) => {
            identifier::compile_identifier(cx, id.name.as_str(), (id.span.start, id.span.end))
        }

        Expression::LogicalExpression(l) => binary::compile_logical(cx, l, destination),

        Expression::ConditionalExpression(c) => {
            let destination = destination.unwrap_or_else(|| cx.alloc_scratch());
            compile_conditional_into(cx, c, destination)
        }

        Expression::AssignmentExpression(a) => compile_assignment(cx, a),

        Expression::StringLiteral(lit) => {
            let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
            literal::compile_string_literal_into(cx, lit, dst)
        }
        Expression::BigIntLiteral(lit) => {
            let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
            literal::compile_bigint_literal(cx, lit, dst)
        }
        Expression::RegExpLiteral(lit) => {
            let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
            literal::compile_regexp_literal(cx, lit, dst)
        }
        Expression::NumericLiteral(lit) => {
            let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
            Ok(literal::emit_number_constant(
                cx,
                lit.value,
                (lit.span.start, lit.span.end),
                dst,
            ))
        }
        Expression::BooleanLiteral(lit) => {
            let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
            cx.emit_boolean(dst, lit.value, (lit.span.start, lit.span.end));
            Ok(dst)
        }

        Expression::UnaryExpression(u) => unary::compile_unary(cx, u),

        // §13.16 — `(a, b, c)`. Evaluate each in order, return the
        // last value.
        // <https://tc39.es/ecma262/#sec-comma-operator>
        Expression::SequenceExpression(s) => {
            let span = (s.span.start, s.span.end);
            let Some((last, leading)) = s.expressions.split_last() else {
                let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
                cx.emit(Op::LoadUndefined, [Operand::Register(dst)], span);
                return Ok(dst);
            };
            for expr in leading {
                compile_effect(cx, expr, span)?;
            }
            return compile_expr_to(cx, last, None, destination, span);
        }

        Expression::TemplateLiteral(t) => compile_template_literal(cx, t),

        // §13.3.11 TaggedTemplate — `tag` call with `(strings, ...exprs)`.
        // <https://tc39.es/ecma262/#sec-tagged-templates>
        Expression::TaggedTemplateExpression(t) => compile_tagged_template(cx, t, false),

        // §13.3.9 Optional Chaining (`a?.b`, `a?.[k]`, `a?.()`).
        // <https://tc39.es/ecma262/#sec-optional-chains>
        Expression::ChainExpression(c) => compile_chain(cx, c, MemberUse::Read).map(|r| r.0),
        Expression::StaticMemberExpression(_)
        | Expression::ComputedMemberExpression(_)
        | Expression::PrivateFieldExpression(_) => {
            compile_member(cx, expr.to_member_expression(), MemberUse::Read, None).map(|r| r.0)
        }

        // §13.10.1 — `#name in obj` private-name membership probe.
        // <https://tc39.es/ecma262/#sec-relational-operators-runtime-semantics-evaluation>
        Expression::PrivateInExpression(p) => binary::compile_private_in(cx, p, enclosing_span),

        Expression::BinaryExpression(b) => binary::compile_binary(cx, b, destination),

        Expression::CallExpression(call) => compile_call(cx, call, false, None),
        Expression::NewExpression(new_expr) => construct::compile_construct(
            cx,
            unwrap_ts_expr(&new_expr.callee),
            &new_expr.arguments,
            (new_expr.span.start, new_expr.span.end),
        ),

        Expression::ArrayExpression(arr) => object_array::compile_array_literal(cx, arr),

        Expression::ObjectExpression(obj) => object_array::compile_object_literal(cx, obj),

        Expression::JSXElement(element) => jsx::compile_jsx_element(cx, element),

        Expression::JSXFragment(fragment) => jsx::compile_jsx_fragment(cx, fragment),

        Expression::FunctionExpression(f) => {
            let span = (f.span.start, f.span.end);
            let name =
                f.id.as_ref()
                    .map(|id| id.name.as_str().to_string())
                    .unwrap_or_else(|| inferred_name.unwrap_or("<anonymous>").to_string());
            // §15.2.5 — a NAMED function expression binds its own name in
            // a funcEnv the function itself owns (`LoadSelf`), so the name
            // resolves to the very closure every call. §20.2.1.1
            // CreateDynamicFunction's `function anonymous(...)` binds
            // nothing.
            let dynamic_fn_no_self = std::mem::take(&mut cx.next_fn_expr_no_self_binding);
            let record = if f.id.is_some() && !dynamic_fn_no_self {
                compile_named_function_expression(
                    cx,
                    &name,
                    &f.params,
                    &f.body,
                    span,
                    f.r#async,
                    f.generator,
                )?
            } else {
                compile_function_full(
                    cx,
                    &name,
                    &f.params,
                    &f.body,
                    span,
                    f.r#async,
                    f.generator,
                    false,
                )?
            };
            let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
            emit_make_callable(cx, dst, &record, span);
            Ok(dst)
        }

        Expression::ArrowFunctionExpression(a) => {
            let span = (a.span.start, a.span.end);
            let record = compile_arrow_function(cx, a, inferred_name, span)?;
            let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
            emit_make_callable(cx, dst, &record, span);
            Ok(dst)
        }

        Expression::ClassExpression(class) => {
            let name = class.id.as_ref().map(|id| id.name.as_str().to_string());
            compile_class(cx, class, name.as_deref().or(inferred_name))
        }

        Expression::NewTarget(meta) => Ok(import_meta::compile_new_target(
            cx,
            (meta.span.start, meta.span.end),
        )),
        Expression::ImportMeta(meta) => {
            import_meta::compile_import_meta(cx, (meta.span.start, meta.span.end))
        }

        Expression::ImportExpression(imp) => import_meta::compile_import(cx, imp, enclosing_span),

        Expression::AwaitExpression(a) => async_ops::compile_await(cx, a, enclosing_span),

        Expression::YieldExpression(y) => async_ops::compile_yield(cx, y, enclosing_span),

        Expression::UpdateExpression(u) => {
            unary::compile_update(cx, u, enclosing_span, unary::UpdateUse::Value)
        }

        other => Err(CompileError::Unsupported {
            node: format!("Expression ({})", expr_kind_name(other)),
            span: expr_span(other),
        }),
    }?;
    if let Some(dst) = destination {
        place_expression_result(cx, result, dst, enclosing_span);
        Ok(dst)
    } else {
        Ok(result)
    }
}

fn compile_conditional_into(
    cx: &mut Compiler,
    conditional: &oxc_ast::ast::ConditionalExpression<'_>,
    destination: u16,
) -> Result<u16, CompileError> {
    let span = (conditional.span.start, conditional.span.end);
    let mark = cx.scratch;
    let to_alternate = compile_condition(cx, &conditional.test, false, span)?;
    cx.reset_scratch(mark);
    binary::branch_operand_into(cx, &conditional.consequent, destination, span)?;
    let to_end = cx.emit_branch_placeholder(Op::Jump, None, span);
    for branch in to_alternate {
        cx.patch_branch_to_here(branch);
    }
    binary::branch_operand_into(cx, &conditional.alternate, destination, span)?;
    cx.patch_branch_to_here(to_end);
    Ok(destination)
}

/// Redirect a freshly compiled expression's final write if it dominates
/// the exit. A branch with multiple producers still needs the move.
pub(crate) fn place_expression_result(
    cx: &mut Compiler,
    source: u16,
    destination: u16,
    span: (u32, u32),
) {
    if source != destination && !cx.retarget_last_write(source, destination) {
        cx.emit_move(destination, source, span);
    }
}

/// Lower a non-static `PropertyKey` to a register holding the
/// runtime key value. Used by destructuring patterns when the
/// key is a computed expression or a primitive literal that we
/// need at runtime (e.g. for delete in object-rest exclusion).
pub(crate) fn compile_expr_as_property_key(
    cx: &mut Compiler,
    key: &oxc_ast::ast::PropertyKey<'_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    use oxc_ast::ast::PropertyKey;
    if let Some(expr) = key.as_expression() {
        return compile_expr(cx, expr, span);
    }
    match key {
        PropertyKey::StaticIdentifier(id) => {
            let r = cx.alloc_scratch();
            let s = cx.intern_string_constant(id.name.as_str());
            cx.emit(
                Op::LoadString,
                [Operand::Register(r), Operand::ConstIndex(s)],
                span,
            );
            Ok(r)
        }
        PropertyKey::PrivateIdentifier(_) => Err(CompileError::Unsupported {
            node: "PrivateIdentifier as property key in pattern".to_string(),
            span,
        }),
        _ => Err(CompileError::Unsupported {
            node: format!("PropertyKey ({key:?}) in pattern"),
            span,
        }),
    }
}
