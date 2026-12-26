//! Expression-level bytecode lowering and numeric coercion helpers.
//!
//! # Contents
//! - [`compile_expr`] — main expression dispatch.
//! - [`compile_effect`] — lowering of an expression whose value is unused.
//! - [`emit_short_circuit`] — shared logical expression and assignment branches.
//! - [`compile_condition`] — lowering of an expression only branched on.
//! - [`compile_expr_into_with_inferred_name`] — destination-aware declaration
//!   initializer lowering.
//! - [`compile_expr_as_property_key`] — property-key coercion for patterns.
//! - [`emit_to_primitive`] — ToPrimitive bytecode emission helper.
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
pub(crate) use binary::{borrowed_operand, borrowed_operand_before, integer_immediate};
mod construct;
pub(crate) mod identifier;
mod import_meta;
mod jsx;
pub(crate) mod literal;
mod member;
pub(crate) mod object_array;
mod unary;

use crate::*;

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
            let value = match borrowed_operand(cx, expr) {
                Some(value) => value,
                None => compile_expr(cx, expr, enclosing_span)?,
            };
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
            unary::compile_update(cx, u, enclosing_span, unary::UpdateUse::Discarded)?;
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
        Expression::ParenthesizedExpression(p) => {
            mark_eager_if_function(cx, &p.expression);
            compile_effect(cx, &p.expression, (p.span.start, p.span.end))?;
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
    let expr = unwrap_ts_expr(expr);
    match expr {
        // §9.1.1.2.1 — an enclosing `with` may shadow `undefined`
        // (`with ({undefined: 1})`), so the constant fold only
        // applies outside `with` bodies.
        Expression::Identifier(id)
            if id.name.as_str() == "undefined" && cx.active_with_envs.is_empty() =>
        {
            let dst = cx.alloc_scratch();
            cx.emit(Op::LoadUndefined, [Operand::Register(dst)], enclosing_span);
            Ok(dst)
        }

        // §19.1 `globalThis` — when the user hasn't shadowed the
        // name, return the runtime's per-Interpreter shared
        // globalThis JsObject.
        // <https://tc39.es/ecma262/#sec-globalthis>
        Expression::Identifier(id)
            if id.name.as_str() == "globalThis"
                && cx.active_with_envs.is_empty()
                && cx.lookup_binding("globalThis").is_none()
                && find_module_import_binding(cx, "globalThis").is_none() =>
        {
            let dst = cx.alloc_scratch();
            cx.emit(Op::LoadGlobalThis, [Operand::Register(dst)], enclosing_span);
            Ok(dst)
        }

        Expression::NullLiteral(lit) => {
            let dst = cx.alloc_scratch();
            cx.emit(
                Op::LoadPrimitive,
                otter_bytecode::PrimitiveLiteral::Null.operands(dst),
                (lit.span.start, lit.span.end),
            );
            Ok(dst)
        }

        Expression::ThisExpression(t) => {
            let span = (t.span.start, t.span.end);
            let dst = cx.alloc_scratch();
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

        Expression::Identifier(id) => identifier::compile_identifier(cx, id, enclosing_span),

        Expression::LogicalExpression(l) => binary::compile_logical(cx, l, enclosing_span),

        Expression::ConditionalExpression(c) => {
            let destination = cx.alloc_scratch();
            compile_conditional_into(cx, c, destination)
        }

        Expression::AssignmentExpression(a) => compile_assignment(cx, a),

        Expression::StringLiteral(lit) => literal::compile_string_literal(cx, lit, enclosing_span),

        Expression::BigIntLiteral(lit) => literal::compile_bigint_literal(cx, lit, enclosing_span),

        Expression::RegExpLiteral(lit) => literal::compile_regexp_literal(cx, lit, enclosing_span),

        Expression::NumericLiteral(lit) => {
            literal::compile_numeric_literal(cx, lit, enclosing_span)
        }

        Expression::BooleanLiteral(lit) => {
            literal::compile_boolean_literal(cx, lit, enclosing_span)
        }

        Expression::UnaryExpression(u) => unary::compile_unary(cx, u, enclosing_span),

        // §13.16 — `(a, b, c)`. Evaluate each in order, return the
        // last value.
        // <https://tc39.es/ecma262/#sec-comma-operator>
        Expression::SequenceExpression(s) => {
            let span = (s.span.start, s.span.end);
            let Some((last, leading)) = s.expressions.split_last() else {
                let dst = cx.alloc_scratch();
                cx.emit(Op::LoadUndefined, [Operand::Register(dst)], span);
                return Ok(dst);
            };
            for expr in leading {
                compile_effect(cx, expr, span)?;
            }
            compile_expr(cx, last, span)
        }

        Expression::TemplateLiteral(t) => compile_template_literal(cx, t),

        // §13.3.11 TaggedTemplate — `tag` call with `(strings, ...exprs)`.
        // <https://tc39.es/ecma262/#sec-tagged-templates>
        Expression::TaggedTemplateExpression(t) => compile_tagged_template(cx, t, false),

        // §13.3.9 Optional Chaining (`a?.b`, `a?.[k]`, `a?.()`).
        // <https://tc39.es/ecma262/#sec-optional-chains>
        Expression::ChainExpression(c) => compile_chain_expression(cx, c),

        // §13.3.7 PrivateFieldExpression — `obj.#name`.
        // <https://tc39.es/ecma262/#sec-makeprivatereference>
        Expression::PrivateFieldExpression(p) => {
            member::compile_private_field(cx, p, enclosing_span)
        }

        // §13.10.1 — `#name in obj` private-name membership probe.
        // <https://tc39.es/ecma262/#sec-relational-operators-runtime-semantics-evaluation>
        Expression::PrivateInExpression(p) => binary::compile_private_in(cx, p, enclosing_span),

        Expression::BinaryExpression(b) => binary::compile_binary(cx, b, enclosing_span),

        Expression::StaticMemberExpression(m) => {
            member::compile_static_member(cx, m, enclosing_span)
        }

        // `s[i]` — runtime checks that `s` is a string.
        Expression::ComputedMemberExpression(m) => {
            member::compile_computed_member(cx, m, enclosing_span)
        }

        // `recv.method(arg0, arg1, ...)` — dispatched through the
        // builtin/native method path at run time.
        Expression::CallExpression(call) => compile_method_call(cx, call),

        // `new Callee(args...)` — emits `Op::New`. The runtime
        // allocates the receiver and links its prototype. The
        // built-in `Error` constructor keeps a fast lowering path
        // since it doesn't need a `prototype` chain to work.
        Expression::NewExpression(new_expr) => construct::compile_new(cx, new_expr, enclosing_span),

        Expression::ParenthesizedExpression(p) => {
            mark_eager_if_function(cx, &p.expression);
            compile_expr(cx, &p.expression, (p.span.start, p.span.end))
        }

        Expression::ArrayExpression(arr) => {
            object_array::compile_array_literal(cx, arr, enclosing_span)
        }

        Expression::ObjectExpression(obj) => {
            object_array::compile_object_literal(cx, obj, enclosing_span)
        }

        Expression::JSXElement(element) => jsx::compile_jsx_element(cx, element),

        Expression::JSXFragment(fragment) => jsx::compile_jsx_fragment(cx, fragment),

        Expression::FunctionExpression(f) => {
            let span = (f.span.start, f.span.end);
            let name =
                f.id.as_ref()
                    .map(|id| id.name.as_str().to_string())
                    .unwrap_or_else(|| "<anonymous>".to_string());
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
            let dst = cx.alloc_scratch();
            emit_make_callable(cx, dst, &record, span);
            Ok(dst)
        }

        Expression::ArrowFunctionExpression(a) => {
            let span = (a.span.start, a.span.end);
            let record = compile_arrow_function(cx, a, span)?;
            let dst = cx.alloc_scratch();
            emit_make_callable(cx, dst, &record, span);
            Ok(dst)
        }

        Expression::ClassExpression(class) => {
            let name = class.id.as_ref().map(|id| id.name.as_str().to_string());
            compile_class(cx, class, name.as_deref())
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

        // §15.5 — `yield expr` inside a generator body. Lowered to
        // [`Op::Yield`]; the result register receives whatever value
        // the next `.next(arg)` call passes back in. `yield*` is
        // not yet implemented and surfaces as `Unsupported`.
        // <https://tc39.es/ecma262/#sec-yield>
        Expression::YieldExpression(y) => async_ops::compile_yield(cx, y, enclosing_span),

        // §13.4 Postfix / Prefix update — `i++` / `++i` / `i--` /
        // `--i`. Foundation handles Identifier targets only; member
        // and computed-member operands fall through to Unsupported
        // (a subsequent slice covers them when test262 surfaces a
        // matching gap).
        // <https://tc39.es/ecma262/#sec-update-expressions>
        Expression::UpdateExpression(u) => {
            unary::compile_update(cx, u, enclosing_span, unary::UpdateUse::Value)
        }

        other => Err(CompileError::Unsupported {
            node: format!("Expression ({})", expr_kind_name(other)),
            span: expr_span(other),
        }),
    }
}

pub(crate) fn compile_expr_with_inferred_name(
    cx: &mut Compiler,
    expr: &Expression<'_>,
    inferred_name: &str,
    enclosing_span: (u32, u32),
) -> Result<u16, CompileError> {
    let expr = unwrap_ts_expr(expr);
    match expr {
        Expression::ParenthesizedExpression(p) => {
            mark_eager_if_function(cx, &p.expression);
            compile_expr_with_inferred_name(
                cx,
                &p.expression,
                inferred_name,
                (p.span.start, p.span.end),
            )
        }
        Expression::FunctionExpression(f) if f.id.is_none() => {
            let span = (f.span.start, f.span.end);
            let record = compile_function_full(
                cx,
                inferred_name,
                &f.params,
                &f.body,
                span,
                f.r#async,
                f.generator,
                false,
            )?;
            let dst = cx.alloc_scratch();
            emit_make_callable(cx, dst, &record, span);
            Ok(dst)
        }
        Expression::ArrowFunctionExpression(a) => {
            let span = (a.span.start, a.span.end);
            let record = compile_arrow_function(cx, a, span)?;
            {
                let module = Rc::clone(&cx.top_mut().module);
                module.borrow_mut().functions[record.function_id as usize].name =
                    inferred_name.to_string();
            }
            let dst = cx.alloc_scratch();
            emit_make_callable(cx, dst, &record, span);
            Ok(dst)
        }
        Expression::ClassExpression(class) if class.id.is_none() => {
            compile_class(cx, class, Some(inferred_name))
        }
        _ => compile_expr(cx, expr, enclosing_span),
    }
}

/// Lower a declaration initializer directly into `destination` when its
/// expression family supports an explicit result register.
///
/// Nested operands still use ordinary [`compile_expr`] snapshots, so later
/// operand side effects cannot mutate an earlier value before it is consumed.
/// Unsupported expression families fall back to a normal result plus one move.
pub(crate) fn compile_expr_into_with_inferred_name(
    cx: &mut Compiler,
    expr: &Expression<'_>,
    inferred_name: &str,
    destination: u16,
    enclosing_span: (u32, u32),
) -> Result<u16, CompileError> {
    let expr = unwrap_ts_expr(expr);
    match expr {
        Expression::Identifier(id)
            if id.name.as_str() == "undefined" && cx.active_with_envs.is_empty() =>
        {
            cx.emit(
                Op::LoadUndefined,
                [Operand::Register(destination)],
                enclosing_span,
            );
            Ok(destination)
        }
        Expression::Identifier(id)
            if id.name.as_str() == "globalThis"
                && cx.active_with_envs.is_empty()
                && cx.lookup_binding("globalThis").is_none()
                && find_module_import_binding(cx, "globalThis").is_none() =>
        {
            cx.emit(
                Op::LoadGlobalThis,
                [Operand::Register(destination)],
                enclosing_span,
            );
            Ok(destination)
        }
        Expression::NullLiteral(literal) => {
            cx.emit(
                Op::LoadPrimitive,
                otter_bytecode::PrimitiveLiteral::Null.operands(destination),
                (literal.span.start, literal.span.end),
            );
            Ok(destination)
        }
        Expression::ThisExpression(this) => {
            cx.emit_load_this(destination, (this.span.start, this.span.end));
            Ok(destination)
        }
        Expression::ParenthesizedExpression(parenthesized) => {
            mark_eager_if_function(cx, &parenthesized.expression);
            compile_expr_into_with_inferred_name(
                cx,
                &parenthesized.expression,
                inferred_name,
                destination,
                (parenthesized.span.start, parenthesized.span.end),
            )
        }
        Expression::BinaryExpression(binary) => {
            binary::compile_binary_into(cx, binary, enclosing_span, destination)
        }
        Expression::LogicalExpression(logical) => {
            binary::compile_logical_into(cx, logical, destination)
        }
        Expression::ConditionalExpression(conditional) => {
            compile_conditional_into(cx, conditional, destination)
        }
        Expression::StringLiteral(literal) => {
            literal::compile_string_literal_into(cx, literal, enclosing_span, destination)
        }
        Expression::BigIntLiteral(literal) => {
            literal::compile_bigint_literal_into(cx, literal, enclosing_span, destination)
        }
        Expression::RegExpLiteral(literal) => {
            literal::compile_regexp_literal_into(cx, literal, enclosing_span, destination)
        }
        Expression::NumericLiteral(literal) => {
            literal::compile_numeric_literal_into(cx, literal, enclosing_span, destination)
        }
        Expression::BooleanLiteral(literal) => {
            literal::compile_boolean_literal_into(cx, literal, enclosing_span, destination)
        }
        Expression::SequenceExpression(sequence) => {
            let span = (sequence.span.start, sequence.span.end);
            let Some((last, preceding)) = sequence.expressions.split_last() else {
                cx.emit(Op::LoadUndefined, [Operand::Register(destination)], span);
                return Ok(destination);
            };
            for expression in preceding {
                compile_effect(cx, expression, span)?;
            }
            let result = compile_expr(cx, last, span)?;
            cx.emit_move(destination, result, span);
            Ok(destination)
        }
        _ => {
            let result = compile_expr_with_inferred_name(cx, expr, inferred_name, enclosing_span)?;
            place_expression_result(cx, result, destination, enclosing_span);
            Ok(destination)
        }
    }
}

fn compile_conditional_into(
    cx: &mut Compiler,
    conditional: &oxc_ast::ast::ConditionalExpression<'_>,
    destination: u16,
) -> Result<u16, CompileError> {
    let span = (conditional.span.start, conditional.span.end);
    let to_alternate = compile_condition(cx, &conditional.test, false, span)?;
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

/// Emit `Op::ToPrimitive(hint)` reading from `src_reg` and writing
/// into a fresh scratch register; return the scratch register.
///
/// Used by the `+` lowering path to satisfy §13.15.4
/// `ApplyStringOrNumericBinaryOperator` step 1: both operands must
/// pass through `ToPrimitive(default)` before the runtime decides
/// between string concat and numeric add. The runtime fast-path
/// short-circuits on already-primitive values, so the extra
/// instruction is cheap.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-toprimitive>
pub(crate) fn emit_to_primitive(
    cx: &mut Compiler,
    src_reg: u16,
    hint: &str,
    span: (u32, u32),
) -> u16 {
    let dst = cx.alloc_scratch();
    let hint_idx = cx.intern_string_constant(hint);
    cx.emit(
        Op::ToPrimitive,
        [
            Operand::Register(dst),
            Operand::Register(src_reg),
            Operand::ConstIndex(hint_idx),
        ],
        span,
    );
    dst
}

/// A function expression that is called or parenthesized where it is
/// created runs right away (the V8 IIFE / PIFE heuristic): compile its
/// body now rather than at its first call.
pub(crate) fn mark_eager_if_function(cx: &mut Compiler, expr: &Expression<'_>) {
    if matches!(
        unwrap_ts_expr(expr),
        Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)
    ) {
        cx.next_fn_eager = true;
    }
}
