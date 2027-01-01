//! Loop headers, per-iteration environments and backedges.
//!
//! # Contents
//! - Shared while and classic for tests, updates and context copies
//! - for-of iterator lowering
//! - for-in snapshot and live deletion checks on a single boxed receiver
//! - loop-head declaration setup and ordinary assignment targets
//!
//! # Invariants
//! - The continue target precedes the next test or update. Only a branch
//!   leaving a for-of loop crosses its iterator cleanup.
//! - A `let` / `const` head binds in a fresh `ForHead` scope per iteration
//!   (§14.7.5.6): the scope's context, when one is needed, is created after
//!   fetching the next value and before the head binds, with the enclosing context as
//!   its parent. The right-hand side runs in a separate TDZ scope holding the
//!   head names (§14.7.5.12); it owns a context only when a closure or eval
//!   in the right-hand side can observe them.
//!
//! # See also
//! - `statements` for general statement dispatch

use crate::*;

pub(crate) fn compile_for_statement(
    cx: &mut Compiler,
    s: &oxc_ast::ast::ForStatement<'_>,
) -> Result<(), CompileError> {
    use oxc_ast::ast::{ForStatementInit, VariableDeclarationKind};
    let span = (s.span.start, s.span.end);
    cx.emit_completion_reset(span);
    cx.enter_scope(otter_bytecode::ScopeKind::ForHead);
    let mut copy = None;
    if let Some(init) = &s.init {
        let mark = cx.scratch;
        if let ForStatementInit::VariableDeclaration(decl) = init {
            if !decl.kind.is_var() {
                let unit = Rc::clone(&cx.capture);
                pre_declare_lexical_bindings(
                    cx,
                    unit.loop_lexicals(decl),
                    (decl.span.start, decl.span.end),
                )?;
            }
            compile_variable_declaration(cx, decl)?;
            if decl.kind == VariableDeclarationKind::Let
                && let Some(crate::scope::CtxReg::Reg(reg)) =
                    cx.scopes.last().and_then(|s| s.context).map(|ctx| ctx.reg)
            {
                copy = Some(reg);
            }
        } else if let Some(expr) = init_to_expression(init) {
            compile_effect(cx, expr, span)?;
        }
        cx.reset_scratch(mark);
    }
    compile_test_loop(cx, s.test.as_ref(), &s.body, s.update.as_ref(), copy, span)?;
    cx.exit_scope();
    Ok(())
}

/// Copy captured let bindings before the first test and before every
/// update. Without an update or copy, continue goes straight to the test.
pub(crate) fn compile_test_loop(
    cx: &mut Compiler,
    test: Option<&Expression<'_>>,
    body: &Statement<'_>,
    update: Option<&Expression<'_>>,
    copy: Option<u16>,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let copy_head = |cx: &mut Compiler| {
        if let Some(reg) = copy {
            cx.emit(
                Op::CopyContext,
                [Operand::Register(reg), Operand::Register(reg)],
                span,
            );
        }
    };
    copy_head(cx);
    let top = cx.next_pc();
    let exits = if let Some(test) = test {
        crate::expr::compile_condition(cx, test, false, span)?
    } else {
        Vec::new()
    };
    compile_statement(cx, body)?;
    let repeat = if copy.is_some() || update.is_some() {
        cx.next_pc()
    } else {
        top
    };
    copy_head(cx);
    if let Some(update) = update {
        compile_effect(cx, update, span)?;
    }
    emit_backedge(cx, top, span);
    cx.bind_here(exits);
    cx.leave_target(Some(repeat));
    Ok(())
}

fn emit_backedge(cx: &mut Compiler, top: u32, span: (u32, u32)) {
    let edge = cx.emit_branch_placeholder(Op::Jump, None, span);
    cx.patch_branch(edge, top);
}

/// Fetch and inspect the result outside the protected range. Only the
/// binding and body close the iterator if they fail.
pub(crate) fn compile_for_of_statement(
    cx: &mut Compiler,
    s: &oxc_ast::ast::ForOfStatement<'_>,
) -> Result<(), CompileError> {
    let span = (s.span.start, s.span.end);
    cx.emit_completion_reset(span);
    let is_for_await = s.r#await;

    // §14.7.5.12 ForIn/OfHeadEvaluation — the right-hand side runs with
    // the head's `let` / `const` names in their TDZ.
    let unit = Rc::clone(&cx.capture);
    let head_names = per_iteration_head_names(&unit, &s.left);
    let iterable_reg = compile_head_rhs(cx, head_names, &s.right, span)?;
    let iter_reg = cx.open_iterator(iterable_reg, is_for_await, span);
    let async_next = is_for_await.then(|| {
        let next = cx.alloc_scratch();
        cx.emit_load_property(next, iter_reg, "next", span);
        next
    });
    let value_reg = cx.alloc_scratch();
    let done_reg = cx.alloc_scratch();

    let loop_top = cx.next_pc();
    let exit_jmp = if let Some(next) = async_next {
        let mark = cx.scratch;
        let result = cx.alloc_scratch();
        cx.emit(
            Op::CallWithThis,
            [
                Operand::Register(result),
                Operand::Register(next),
                Operand::Register(iter_reg),
                Operand::ConstIndex(0),
            ],
            span,
        );
        let exit = cx.branch_on_iterator_done(result, done_reg, true, span);
        cx.emit_load_property(value_reg, result, "value", span);
        cx.reset_scratch(mark);
        exit
    } else {
        cx.emit_iterator_next(iter_reg, value_reg, done_reg, span);
        cx.emit_branch_placeholder(Op::JumpIfTrue, Some(done_reg), span)
    };

    cx.enter_iterator_scope();
    compile_iteration(cx, head_names, &s.left, value_reg, &s.body, span)?;
    emit_backedge(cx, loop_top, span);
    cx.finish_iterator_scope(
        iter_reg,
        crate::iteration::IteratorExit::Loop {
            is_async: is_for_await,
        },
        span,
    );
    cx.patch_branch_to_here(exit_jmp);
    cx.leave_target(Some(loop_top));
    Ok(())
}

fn per_iteration_head_names<'u>(
    unit: &'u capture::CaptureFacts,
    head: &oxc_ast::ast::ForStatementLeft<'_>,
) -> &'u [capture::Lexical] {
    match head {
        oxc_ast::ast::ForStatementLeft::VariableDeclaration(decl) if !decl.kind.is_var() => {
            unit.loop_lexicals(decl)
        }
        _ => &[],
    }
}

/// Snapshot enumerable names once and skip deleted keys at iteration time.
pub(crate) fn compile_for_in_statement(
    cx: &mut Compiler,
    s: &oxc_ast::ast::ForInStatement<'_>,
) -> Result<(), CompileError> {
    let span = (s.span.start, s.span.end);
    cx.emit_completion_reset(span);

    // §B.3.6 — `for (var x = init in expr)`: the legacy initializer
    // evaluates and assigns the var binding BEFORE the enumerated
    // expression (sloppy-only web-compat grammar).
    if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(decl) = &s.left
        && matches!(decl.kind, oxc_ast::ast::VariableDeclarationKind::Var)
        && decl.declarations.first().is_some_and(|d| d.init.is_some())
    {
        compile_variable_declaration(cx, decl)?;
    }

    // §14.7.5.12 — evaluate the RHS in the head TDZ. Nullish values
    // skip enumeration. One ToObject supplies both the snapshot and the
    // live deletion checks, even when the body reassigns the RHS binding.
    let unit = Rc::clone(&cx.capture);
    let head_names = per_iteration_head_names(&unit, &s.left);
    let rhs = compile_head_rhs(cx, head_names, &s.right, span)?;
    let nullish = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(rhs), span);
    let receiver = cx.alloc_scratch();
    cx.emit(
        Op::ToObject,
        [Operand::Register(receiver), Operand::Register(rhs)],
        span,
    );
    let keys_reg = cx.alloc_scratch();
    cx.emit(
        Op::ForInKeys,
        [Operand::Register(keys_reg), Operand::Register(receiver)],
        span,
    );

    // The snapshot is a private array. Its order and length are fixed.
    let length_reg = cx.alloc_scratch();
    cx.emit_load_property(length_reg, keys_reg, "length", span);
    let index_reg = cx.alloc_scratch();
    cx.emit(
        Op::LoadInt32,
        [Operand::Register(index_reg), Operand::Imm32(0)],
        span,
    );

    let value_reg = cx.alloc_scratch();
    let has_next_reg = cx.alloc_scratch();

    let loop_top = cx.next_pc();
    cx.emit(
        Op::LessThan,
        [
            Operand::Register(has_next_reg),
            Operand::Register(index_reg),
            Operand::Register(length_reg),
        ],
        span,
    );
    let exit_jmp = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(has_next_reg), span);
    MemberReference::Public(keys_reg, MemberKey::Computed(index_reg)).load(cx, value_reg, span);
    cx.emit(
        Op::Increment,
        [
            Operand::Register(index_reg),
            Operand::Register(index_reg),
            Operand::Imm32(1),
        ],
        span,
    );

    // Deleted-during-enumeration skip (§14.7.5.10): absent keys loop
    // straight back to the next snapshot entry.
    let present_reg = cx.alloc_scratch();
    cx.emit(
        Op::HasProperty,
        [
            Operand::Register(present_reg),
            Operand::Register(value_reg),
            Operand::Register(receiver),
        ],
        span,
    );
    let skip_jmp = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(present_reg), span);
    cx.patch_branch(skip_jmp, loop_top);

    compile_iteration(cx, head_names, &s.left, value_reg, &s.body, span)?;
    emit_backedge(cx, loop_top, span);
    cx.patch_branch_to_here(exit_jmp);
    cx.patch_branch_to_here(nullish);
    cx.leave_target(Some(loop_top));
    Ok(())
}

/// Evaluate a `for-in` / `for-of` right-hand side. With `let` / `const`
/// head names, it runs inside a TDZ scope declaring them uninitialized
/// (§14.7.5.12); a name a closure or direct eval in the right-hand side can
/// observe takes a slot of that scope's hole-initialized context.
fn compile_head_rhs(
    cx: &mut Compiler,
    names: &[capture::Lexical],
    rhs: &Expression<'_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    if names.is_empty() {
        return compile_expr(cx, rhs, span);
    }
    let range = oxc_span::GetSpan::span(rhs);
    let rhs_eval = cx.capture.expression_contains_eval(rhs);
    cx.enter_scope(otter_bytecode::ScopeKind::ForHead);
    let result = (|| {
        let unit = Rc::clone(&cx.capture);
        for binding in names {
            let name = unit.name(binding.name);
            if cx.lookup_in_current_scope(name).is_some() {
                continue;
            }
            let observed = cx.captured_names.contains(name)
                && (rhs_eval
                    || cx
                        .capture
                        .references_in_range(name, (range.start, range.end)));
            cx.declare_storage(name, lexical_kind(binding.constant), span, observed, None)?;
        }
        compile_expr(cx, rhs, span)
    })();
    cx.exit_scope();
    result
}

/// Each entry creates fresh lexical bindings. Release head temporaries
/// before compiling the body, retaining the declared slots and contexts.
fn compile_iteration(
    cx: &mut Compiler,
    names: &[capture::Lexical],
    head: &oxc_ast::ast::ForStatementLeft<'_>,
    src: u16,
    body: &Statement<'_>,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let mark = cx.scratch;
    cx.enter_scope(otter_bytecode::ScopeKind::ForHead);
    pre_declare_lexical_bindings(cx, names, span)?;
    bind_for_in_of_head(cx, head, src, span)?;
    cx.reset_scratch(mark);
    compile_statement(cx, body)?;
    cx.exit_scope();
    cx.reset_scratch(mark);
    Ok(())
}

/// Declarations initialize the iteration scope or assign a hoisted var.
/// Other loop heads use the ordinary assignment target after IteratorNext.
fn bind_for_in_of_head(
    cx: &mut Compiler,
    head: &oxc_ast::ast::ForStatementLeft<'_>,
    src: u16,
    span: (u32, u32),
) -> Result<(), CompileError> {
    use oxc_ast::ast::ForStatementLeft;
    if let ForStatementLeft::VariableDeclaration(decl) = head {
        let [declarator] = decl.declarations.as_slice() else {
            return Err(CompileError::Unsupported {
                node: "multiple declarations in iteration head".to_owned(),
                span,
            });
        };
        let mode = BindingMode::declaration(decl.kind);
        return Pattern::binding(&declarator.id, mode).bind_value(cx, src, span);
    }
    // Legacy call targets in a loop throw at evaluation, unlike a target
    // inside a destructuring pattern, which is an early error.
    if let ForStatementLeft::StaticMemberExpression(member) = head
        && crate::assignment::is_invalid_assignment_target_member(member)
    {
        crate::assignment::compile_invalid_assignment_target(cx, &member.object, span)?;
        return Ok(());
    }
    let target = head
        .as_assignment_target()
        .expect("non-declaration iteration head");
    Pattern::assignment(target).bind_value(cx, src, span)
}
