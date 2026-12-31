//! Statement-level bytecode lowering and statement-specific helpers.
//!
//! # Contents
//! - general statement dispatch and direct returns for both function body forms
//! - shared lowering of ordinary, exported and loop declarations
//! - switch lowering
//! - label lowering
//!
//! # Invariants
//! - Statement lowering keeps transient results in scratch registers and may
//!   lower a declaration initializer directly into its register-backed binding.
//! - A statement releases its temporaries when it completes: only bindings it
//!   declared into the enclosing scope, the contexts of scopes still active,
//!   and an observable completion result the enclosing form still reads, keep
//!   their registers. A statement list therefore needs the window of its
//!   widest statement, not the sum.
//! - A `for (let …;;)` head's context is copied (§14.7.4.4
//!   CreatePerIterationEnvironment) after the initializer and before each
//!   increment, so each iteration's closures keep their own bindings.
//! - Switch lexical references across clauses use checked context storage;
//!   an unrelated clause entry cannot bypass their TDZ.
//! - Switch selectors share temporary register space. Their result dies at
//!   the conditional jump; the discriminant and case bindings stay live.
//!
//! # See also
//! - `for_loops` and `try_catch`

use crate::*;

/// Emit a direct return on each selected path. Only strict functions that
/// permit proper tail calls can discard their frame (§15.10.3).
///
/// Each emitted tail call is followed by an `Op::Return` reading
/// the call's dst: in the optimised path the dispatcher discards the
/// current frame and never reaches it, but if the runtime must fall
/// back to an ordinary call (constructor / async) that `Return`
/// performs the normal return. Callers lower only a `return` that no
/// enclosing construct observes this way.
pub(crate) fn compile_direct_return(
    cx: &mut Compiler,
    expr: &oxc_ast::ast::Expression<'_>,
    span: (u32, u32),
) -> Result<(), CompileError> {
    use oxc_ast::ast::Expression;
    let tail = cx.is_strict && cx.proper_tail_calls;
    let mark = cx.scratch;
    let expr = unwrap_ts_expr(expr);
    let result = match expr {
        Expression::ParenthesizedExpression(p) => {
            return compile_direct_return(cx, &p.expression, span);
        }
        Expression::SequenceExpression(seq) => {
            let Some((last, effects)) = seq.expressions.split_last() else {
                cx.emit(Op::ReturnUndefined, [], span);
                return Ok(());
            };
            for effect in effects {
                compile_effect(cx, effect, span)?;
                cx.reset_scratch(mark);
            }
            return compile_direct_return(cx, last, span);
        }
        Expression::ConditionalExpression(c) => {
            let to_else = crate::expr::compile_condition(cx, &c.test, false, span)?;
            cx.reset_scratch(mark);
            compile_direct_return(cx, &c.consequent, span)?;
            // Every consequent path has returned. The alternate can reuse
            // both its temporaries and those of the condition.
            cx.reset_scratch(mark);
            for branch in to_else {
                cx.patch_branch_to_here(branch);
            }
            return compile_direct_return(cx, &c.alternate, span);
        }
        Expression::LogicalExpression(l) => {
            let left = crate::expr::compile_operand(cx, &l.left, None, span)?;
            let to_right = crate::expr::emit_logical_rhs_branch(cx, l.operator, left, span);
            cx.emit(Op::Return, [Operand::Register(left)], span);
            cx.reset_scratch(mark);
            cx.patch_branch_to_here(to_right);
            return compile_direct_return(cx, &l.right, span);
        }
        Expression::CallExpression(call) if tail => {
            crate::calls::compile_call(cx, call, true, None)?
        }
        Expression::TaggedTemplateExpression(t) if tail => {
            crate::template::compile_tagged_template(cx, t, true)?
        }
        _ => crate::expr::compile_operand(cx, expr, None, span)?,
    };
    cx.emit(Op::Return, [Operand::Register(result)], span);
    Ok(())
}

/// Compile one statement. Returns `Some(reg)` when the statement is
/// an `ExpressionStatement` whose value should propagate as the
/// program's completion value; `None` otherwise.
/// Compile one `if` branch statement. §B.3.2 — a sloppy-mode
/// single-statement function declaration (`if (x) function f() {}`)
/// behaves like a block containing only the declaration: the
/// function instantiates into a fresh block scope (never reusing a
/// same-named outer binding) and its Annex B var-scope sync runs
/// through the regular `FunctionDeclaration` arm. The name is
/// temporarily dropped from `hoisted_function_names` so a same-named
/// top-level hoisted declaration doesn't suppress this branch's
/// instantiation.
fn compile_if_branch_statement(
    cx: &mut Compiler,
    stmt: &Statement<'_>,
) -> Result<Option<u16>, CompileError> {
    if let Statement::FunctionDeclaration(f) = stmt
        && !f.declare
        && !cx.is_strict
    {
        let name = f.id.as_ref().map(|id| id.name.as_str().to_string());
        cx.enter_scope(otter_bytecode::ScopeKind::Block);
        let removed = name
            .as_ref()
            .is_some_and(|name| cx.top_mut().hoisted_function_names.remove(name));
        let result = compile_statement(cx, stmt);
        if removed && let Some(name) = name {
            cx.top_mut().hoisted_function_names.insert(name);
        }
        cx.exit_scope();
        return result;
    }
    compile_statement(cx, stmt)
}

/// Compile one statement whose completion value the caller may consume.
///
/// Every temporary the statement allocated is released when it finishes, so a
/// statement list costs the register window of its largest statement rather
/// than the sum of all of them. Two kinds of register outlive the statement and
/// stay reserved: a binding the statement declared into the enclosing scope,
/// and — while a completion value is observable — the returned result register,
/// which the enclosing form reads right after this call.
pub(crate) fn compile_statement(
    cx: &mut Compiler,
    stmt: &Statement<'_>,
) -> Result<Option<u16>, CompileError> {
    compile_statement_releasing(cx, stmt, true)
}

/// Compile one statement of a list whose completion value the caller discards.
///
/// The statement's result register is released with its other temporaries;
/// an observable completion value already reached the completion register
/// through [`FunctionContext::emit_completion_value`].
pub(crate) fn compile_discarded_statement(
    cx: &mut Compiler,
    stmt: &Statement<'_>,
) -> Result<(), CompileError> {
    compile_statement_releasing(cx, stmt, false).map(drop)
}

fn compile_statement_releasing(
    cx: &mut Compiler,
    stmt: &Statement<'_>,
    keep_result: bool,
) -> Result<Option<u16>, CompileError> {
    let mark = cx.scratch;
    let scope_depth = cx.scopes.len();
    let scope_bindings = cx.scopes.last().map_or(0, |scope| scope.bindings.len());
    let result = compile_statement_body(cx, stmt)?;
    // Contexts of the scopes still active stay live.
    let mut floor = mark.max(cx.context_register_floor());
    // A fallback declaration (one no pre-pass reserved) lands in the
    // enclosing scope and must keep its register for the rest of that scope.
    if cx.scopes.len() == scope_depth
        && let Some(scope) = cx.scopes.last()
        && scope.bindings.len() != scope_bindings
    {
        for info in scope.bindings.values() {
            if let BindingStorage::Register { reg } = info.storage
                && reg >= floor
            {
                floor = reg.saturating_add(1);
            }
        }
    }
    if keep_result
        && cx.completion_tracking()
        && let Some(reg) = result
        && reg >= floor
    {
        floor = reg.saturating_add(1);
    }
    if floor < cx.scratch {
        cx.reset_scratch(floor);
    }
    Ok(result)
}

fn compile_statement_body(
    cx: &mut Compiler,
    stmt: &Statement<'_>,
) -> Result<Option<u16>, CompileError> {
    if is_erased_ts_statement(stmt) {
        return Ok(None);
    }
    if let Some((node, span)) = rejected_ts_statement(stmt) {
        return Err(CompileError::TypeScriptUnsupported {
            node: node.to_string(),
            span,
        });
    }
    match stmt {
        Statement::EmptyStatement(_) => Ok(None),

        Statement::ExpressionStatement(es) => {
            let span = (es.span.start, es.span.end);
            if !cx.completion_tracking() {
                compile_effect(cx, &es.expression, span)?;
                return Ok(None);
            }
            let reg = compile_expr(cx, &es.expression, span)?;
            // §8.4 — thread the statement value into the program
            // completion register immediately, so abrupt exits
            // (break / continue / throw) downstream still observe it.
            cx.emit_completion_value(reg, span);
            Ok(Some(reg))
        }

        Statement::BlockStatement(b) => {
            let span = (b.span.start, b.span.end);
            // §14.2.3 BlockDeclarationInstantiation — lexical names
            // pre-declare (TDZ) and function declarations instantiate
            // on block entry, before any statement runs.
            compile_block_body(cx, &b.body, otter_bytecode::ScopeKind::Block, span)
        }

        Statement::VariableDeclaration(decl) => {
            compile_variable_declaration(cx, decl)?;
            Ok(None)
        }

        Statement::IfStatement(s) => {
            let span = (s.span.start, s.span.end);
            cx.emit_completion_reset(span);
            // §14.6.2 — the completion value is the taken branch's
            // value, or `undefined` when no branch runs (false test
            // with no `else`).
            let completion_reg = cx.alloc_completion_reg(span);
            // A false test jumps past the consequent.
            let to_alternate = crate::expr::compile_condition(cx, &s.test, false, span)?;
            if let Some(cons_reg) = compile_if_branch_statement(cx, &s.consequent)? {
                cx.store_completion(completion_reg, cons_reg, span);
            }
            if let Some(alt) = &s.alternate {
                // After consequent, unconditional JUMP past the
                // alternate.
                let jmp_end = cx.emit_branch_placeholder(Op::Jump, None, span);
                for branch in to_alternate {
                    cx.patch_branch_to_here(branch);
                }
                if let Some(alt_reg) = compile_if_branch_statement(cx, alt)? {
                    cx.store_completion(completion_reg, alt_reg, span);
                }
                cx.patch_branch_to_here(jmp_end);
            } else {
                for branch in to_alternate {
                    cx.patch_branch_to_here(branch);
                }
            }
            Ok(completion_reg)
        }

        Statement::WhileStatement(s) => {
            let span = (s.span.start, s.span.end);
            cx.emit_completion_reset(span);
            // §14.7.3 — the loop's completion value is the last
            // non-empty body completion (undefined if it never runs).
            let completion_reg = cx.alloc_completion_reg(span);
            let loop_top = cx.next_pc();
            cx.push_loop_frame(LoopFrame::iteration());
            let exits = crate::expr::compile_condition(cx, &s.test, false, span)?;
            if let Some(body_reg) = compile_statement(cx, &s.body)? {
                cx.store_completion(completion_reg, body_reg, span);
            }
            // Back-edge jump to loop top.
            let back_jmp = cx.emit_branch_placeholder(Op::Jump, None, span);
            cx.patch_branch(back_jmp, loop_top);
            for exit in exits {
                cx.patch_branch_to_here(exit);
            }
            let frame = cx.loops.pop().expect("loop frame disappeared");
            for pc in frame.continue_patches {
                cx.patch_branch(pc, loop_top);
            }
            for pc in frame.break_patches {
                cx.patch_branch_to_here(pc);
            }
            Ok(completion_reg)
        }

        Statement::DoWhileStatement(s) => {
            let span = (s.span.start, s.span.end);
            cx.emit_completion_reset(span);
            let completion_reg = cx.alloc_completion_reg(span);
            let body_top = cx.next_pc();
            cx.push_loop_frame(LoopFrame::iteration());
            if let Some(body_reg) = compile_statement(cx, &s.body)? {
                cx.store_completion(completion_reg, body_reg, span);
            }
            let continue_target = cx.next_pc();
            for back_jmp in crate::expr::compile_condition(cx, &s.test, true, span)? {
                cx.patch_branch(back_jmp, body_top);
            }
            let frame = cx.loops.pop().expect("loop frame disappeared");
            for pc in frame.continue_patches {
                cx.patch_branch(pc, continue_target);
            }
            for pc in frame.break_patches {
                cx.patch_branch_to_here(pc);
            }
            Ok(completion_reg)
        }

        Statement::ForStatement(s) => {
            let span = (s.span.start, s.span.end);
            cx.emit_completion_reset(span);
            cx.enter_scope(otter_bytecode::ScopeKind::ForHead);
            // Initializer.
            if let Some(init) = &s.init {
                match init {
                    oxc_ast::ast::ForStatementInit::VariableDeclaration(decl) => {
                        // The entire lexical head is in the TDZ before any initializer.
                        if !decl.kind.is_var() {
                            let mut names = Vec::new();
                            collect_lexical_var_names(decl, &mut names);
                            pre_declare_lexical_bindings(
                                cx,
                                &names,
                                (decl.span.start, decl.span.end),
                            )?;
                        }
                        compile_variable_declaration(cx, decl)?;
                    }
                    other => {
                        if let Some(expr) = init_to_expression(other) {
                            compile_expr(cx, expr, span)?;
                        }
                    }
                }
            }
            // §14.7.4.2 ForBodyEvaluation — a `let` head whose bindings
            // live in the head's context gets CreatePerIterationEnvironment
            // semantics: a copy of the context per iteration, so body
            // closures capture distinct bindings. `const` heads (no
            // perIterationBindings) and register-only heads need no copy.
            let per_iteration_ctx = match &s.init {
                Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(decl))
                    if matches!(decl.kind, oxc_ast::ast::VariableDeclarationKind::Let) =>
                {
                    match cx.scopes.last().and_then(|scope| scope.context) {
                        Some(crate::scope::ScopeContext {
                            reg: crate::scope::CtxReg::Reg(reg),
                            ..
                        }) => Some(reg),
                        _ => None,
                    }
                }
                _ => None,
            };
            // Step 2 — the first iteration's environment copies the
            // loop-initialiser values before the first test runs.
            emit_per_iteration_copy(cx, per_iteration_ctx, span);
            // §14.7.4 — completion value is the last non-empty body
            // completion (undefined when the body never runs).
            let completion_reg = cx.alloc_completion_reg(span);
            cx.push_loop_frame(LoopFrame::iteration());
            let test_top = cx.next_pc();
            // Test.
            let exit_patches = match &s.test {
                Some(test) => crate::expr::compile_condition(cx, test, false, span)?,
                None => Vec::new(),
            };
            // Body.
            if let Some(body_reg) = compile_statement(cx, &s.body)? {
                cx.store_completion(completion_reg, body_reg, span);
            }
            // Continue lands on the copy, then the update.
            let update_pc = cx.next_pc();
            // §14.7.4.2 step 3.e — CreatePerIterationEnvironment runs
            // before the increment, so the increment mutates the *next*
            // iteration's bindings while this iteration's closures keep
            // their values.
            emit_per_iteration_copy(cx, per_iteration_ctx, span);
            if let Some(update) = &s.update {
                compile_effect(cx, update, span)?;
            }
            let back_jmp = cx.emit_branch_placeholder(Op::Jump, None, span);
            cx.patch_branch(back_jmp, test_top);
            for exit in exit_patches {
                cx.patch_branch_to_here(exit);
            }
            let frame = cx.loops.pop().expect("loop frame disappeared");
            for pc in frame.continue_patches {
                cx.patch_branch(pc, update_pc);
            }
            for pc in frame.break_patches {
                cx.patch_branch_to_here(pc);
            }
            cx.exit_scope();
            Ok(completion_reg)
        }

        Statement::ForOfStatement(s) => compile_for_of_statement(cx, s),

        Statement::BreakStatement(s) => {
            let span = (s.span.start, s.span.end);
            // §14.13 / §13.15: `break label;` targets the matching
            // labelled enclosing statement (loop or switch). Bare
            // `break;` targets the innermost loop or switch frame.
            // <https://tc39.es/ecma262/#sec-break-statement>
            let label = s.label.as_ref().map(|id| id.name.as_str().to_string());
            let target_idx = match &label {
                None => cx
                    .loops
                    .len()
                    .checked_sub(1)
                    .ok_or(CompileError::Unsupported {
                        node: "BreakStatement outside any loop or switch".to_string(),
                        span,
                    })?,
                Some(name) => cx
                    .loops
                    .iter()
                    .rposition(|f| f.label.as_deref() == Some(name.as_str()))
                    .ok_or_else(|| CompileError::Unsupported {
                        node: format!("BreakStatement: unknown label `{name}`"),
                        span,
                    })?,
            };
            // §14.15.3 / §7.4.9 — the break leaves through every finally
            // block and open iterator up to and including the target.
            cx.emit_abrupt(crate::control::Command::Break(target_idx), None, span);
            Ok(None)
        }

        Statement::FunctionDeclaration(f) => {
            compile_function_declaration(cx, f)?;
            Ok(None)
        }

        Statement::ReturnStatement(r) => {
            let span = (r.span.start, r.span.end);
            match &r.argument {
                Some(arg) if cx.return_leaves_directly() && !cx.is_async_generator => {
                    compile_direct_return(cx, arg, span)?;
                }
                Some(arg) => {
                    // A name held in its own frame slot is returned in place:
                    // a return through `finally` copies it out before the
                    // finally block runs.
                    let mut reg = crate::expr::compile_operand(cx, arg, None, span)?;
                    // §14.10.1 step 3 — `return <expr>` in an async
                    // generator awaits the value before the return
                    // completion propagates, so an explicit
                    // `return undefined` settles one tick after an
                    // implicit return.
                    if cx.is_async_generator {
                        let awaited = cx.alloc_scratch();
                        cx.emit(
                            Op::Await,
                            [Operand::Register(awaited), Operand::Register(reg)],
                            span,
                        );
                        reg = awaited;
                    }
                    cx.emit_abrupt(crate::control::Command::Return, Some(reg), span);
                }
                None => cx.emit_abrupt(crate::control::Command::Return, None, span),
            }
            Ok(None)
        }

        Statement::ClassDeclaration(class) => {
            compile_class_declaration(cx, class)?;
            Ok(None)
        }

        Statement::ThrowStatement(s) => {
            let span = (s.span.start, s.span.end);
            let reg = compile_expr(cx, &s.argument, span)?;
            cx.emit(Op::Throw, [Operand::Register(reg)], span);
            Ok(None)
        }

        Statement::TryStatement(s) => compile_try_statement(cx, s),

        Statement::ImportDeclaration(decl) => {
            // Type-only `import type { … }` is erased earlier via
            // `is_erased_ts_statement`. Runtime bindings are already resolved.
            // Spec: <https://tc39.es/ecma262/#sec-imports>
            let span = (decl.span.start, decl.span.end);
            if cx.module_state.is_none() {
                return Err(CompileError::Unsupported {
                    node: "ImportDeclaration outside ES-module fragment".to_string(),
                    span,
                });
            }
            Ok(None)
        }

        Statement::ExportDeclaration(decl) => {
            // `export let x = …` / `export function f() {…}` /
            // `export class C {…}` — the inner declaration compiles via the
            // regular path and the export mirror runs because the pre-pass
            // added the name to `exported_names`.
            //
            // Spec: <https://tc39.es/ecma262/#sec-exports>
            let span = (decl.span.start, decl.span.end);
            if cx.module_state.is_none() {
                return Err(CompileError::Unsupported {
                    node: "ExportDeclaration outside ES-module fragment".to_string(),
                    span,
                });
            }
            use oxc_ast::ast::Declaration;
            match &decl.declaration {
                Declaration::VariableDeclaration(v) => compile_variable_declaration(cx, v)?,
                Declaration::FunctionDeclaration(f) => compile_function_declaration(cx, f)?,
                Declaration::ClassDeclaration(c) => compile_class_declaration(cx, c)?,
                _ => {
                    return Err(CompileError::Unsupported {
                        node: "non-runtime export declaration".into(),
                        span,
                    });
                }
            }
            Ok(None)
        }

        // Named exports have no evaluation effect. A local declaration
        // publishes its own writes, and the linker owns indirect exports.
        Statement::ExportNamedDeclaration(decl) => {
            let span = (decl.span.start, decl.span.end);
            if cx.module_state.is_none() {
                return Err(CompileError::Unsupported {
                    node: "named export outside ES-module fragment".into(),
                    span,
                });
            }
            if !decl.export_kind.is_type() {
                for spec in &decl.specifiers {
                    let local = module_export_name_to_str(&spec.local);
                    if find_module_import_binding(cx, &local).is_none()
                        && cx.lookup_binding(&local).is_none()
                    {
                        return Err(CompileError::Syntax {
                            messages: vec![format!("export of undeclared `{local}`")],
                            diagnostics: Vec::new(),
                        });
                    }
                }
            }
            Ok(None)
        }
        Statement::ExportFromDeclaration(decl) => {
            if cx.module_state.is_none() {
                return Err(CompileError::Unsupported {
                    node: "export from outside ES-module fragment".into(),
                    span: (decl.span.start, decl.span.end),
                });
            }
            Ok(None)
        }

        Statement::ExportDefaultDeclaration(decl) => {
            // `export default expr` — evaluate the expression
            // then store on `module_env.default`.
            //
            // Spec: <https://tc39.es/ecma262/#sec-exports-runtime-semantics-evaluation>
            let span = (decl.span.start, decl.span.end);
            if cx.module_state.is_none() {
                return Err(CompileError::Unsupported {
                    node: "ExportDefaultDeclaration outside ES-module fragment".to_string(),
                    span,
                });
            }
            let value_reg = match &decl.declaration {
                oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    // §15.2 — a named `export default function f(){}`
                    // is a HoistableDeclaration: the closure was
                    // already compiled and bound to `f` (and
                    // published by its local name) by
                    // [`hoist_function_declarations`]. The source-
                    // position arm becomes a pure no-op so the
                    // hoist's instructions stay the single source
                    // of truth.
                    let hoisted_name =
                        f.id.as_ref()
                            .map(|id| id.name.as_str().to_string())
                            .filter(|name| cx.hoisted_function_names.contains(name));
                    if hoisted_name.is_some() {
                        return Ok(None);
                    }
                    // Anonymous default function/generator was hoisted +
                    // mirrored at instantiation (§15.2.1.7); skip here.
                    if f.id.is_none() && !f.declare && cx.top_mut().default_function_hoisted {
                        return Ok(None);
                    }
                    let name =
                        f.id.as_ref()
                            .map(|id| id.name.as_str().to_string())
                            .unwrap_or_else(|| "default".to_string());
                    cx.next_fn_declaration = f.id.is_some();
                    let record = compile_function_full(
                        cx,
                        &name,
                        &f.params,
                        &f.body,
                        span,
                        f.r#async,
                        f.generator,
                        false,
                    )?;
                    let dst = cx.alloc_scratch();
                    emit_make_callable(cx, dst, &record, span);
                    dst
                }
                oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(c)
                    if c.id.is_some() =>
                {
                    compile_class_declaration(cx, c)?;
                    return Ok(None);
                }
                oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    compile_class(cx, c, Some("default"))?
                }
                other => {
                    let expr = other.as_expression().ok_or(CompileError::Unsupported {
                        node: "ExportDefaultDeclaration: unsupported declaration kind".to_string(),
                        span,
                    })?;
                    compile_expr_with_inferred_name(cx, expr, "default", span)?
                }
            };
            let env_reg = module_env_register(cx, span)?;
            cx.emit_store_property(env_reg, "default", value_reg, span);
            Ok(None)
        }

        Statement::ExportAllDeclaration(decl) => {
            // The linker handles source names. Only host-defined names need
            // the installed source namespace at execution time.
            let span = (decl.span.start, decl.span.end);
            let Some(state) = &cx.module_state else {
                return Err(CompileError::Unsupported {
                    node: "ExportAllDeclaration outside ES-module fragment".to_string(),
                    span,
                });
            };
            if decl.exported.is_none() && !decl.export_kind.is_type() {
                let source = ImportRequest::new(
                    otter_syntax::module_literal_text(&decl.source)?,
                    module_attribute_type(decl.with_clause.as_deref())?,
                );
                let target = state
                    .pre_resolved_imports
                    .get(&source)
                    .unwrap_or(&source.specifier)
                    .clone();
                let target_const = cx.intern_string_constant(&target);
                let src = cx.alloc_scratch();
                cx.emit(
                    Op::ImportNamespace,
                    [
                        Operand::Register(src),
                        Operand::ConstIndex(target_const),
                        Operand::Imm32(otter_bytecode::NamespaceMode::StarSource as i32),
                    ],
                    span,
                );
                cx.emit(
                    Op::StarReexport,
                    [Operand::Register(0), Operand::Register(src)],
                    span,
                );
            }
            Ok(None)
        }

        Statement::ContinueStatement(s) => {
            let span = (s.span.start, s.span.end);
            // §14.8: `continue` targets the innermost real iteration
            // statement (switch frames are skipped per §13.10.1).
            // `continue label;` targets the matching labelled loop.
            // <https://tc39.es/ecma262/#sec-continue-statement>
            let label = s.label.as_ref().map(|id| id.name.as_str().to_string());
            let target_idx = match &label {
                None => cx.loops.iter().rposition(|f| f.is_real_loop).ok_or(
                    CompileError::Unsupported {
                        node: "ContinueStatement outside any loop".to_string(),
                        span,
                    },
                )?,
                Some(name) => {
                    let idx = cx
                        .loops
                        .iter()
                        .rposition(|f| f.label.as_deref() == Some(name.as_str()))
                        .ok_or_else(|| CompileError::Unsupported {
                            node: format!("ContinueStatement: unknown label `{name}`"),
                            span,
                        })?;
                    if !cx.loops[idx].is_real_loop {
                        return Err(CompileError::Unsupported {
                            node: format!("ContinueStatement: label `{name}` does not name a loop"),
                            span,
                        });
                    }
                    idx
                }
            };
            // §7.4.9 — `continue` leaves the constructs inside the target;
            // the target loop itself re-iterates and keeps its iterator.
            cx.emit_abrupt(crate::control::Command::Continue(target_idx), None, span);
            Ok(None)
        }

        Statement::WithStatement(w) => compile_with_statement(cx, w),

        Statement::SwitchStatement(s) => compile_switch_statement(cx, s),

        Statement::ForInStatement(s) => compile_for_in_statement(cx, s),

        Statement::LabeledStatement(s) => compile_labeled_statement(cx, s),

        Statement::DebuggerStatement(_) => Ok(None),

        other => Err(CompileError::Unsupported {
            node: stmt_kind_name(other).to_string(),
            span: stmt_span(other),
        }),
    }
}

/// §14.7.4.4 CreatePerIterationEnvironment — replace the head context with
/// a copy: closures made before this point keep the old bindings; the
/// loop's test / body / increment continue through the fresh ones.
fn emit_per_iteration_copy(cx: &mut Compiler, ctx: Option<u16>, span: (u32, u32)) {
    if let Some(reg) = ctx {
        cx.emit(
            Op::CopyContext,
            [Operand::Register(reg), Operand::Register(reg)],
            span,
        );
    }
}

/// Load the module environment object into a register.
pub(crate) fn module_env_register(
    cx: &mut Compiler,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    cx.load_module_env(span).ok_or(CompileError::Unsupported {
        node: "module environment outside an ES-module fragment".to_string(),
        span,
    })
}

/// Lower `switch (disc) { case ...; default: ...; }` per ECMA-262
/// §14.12 SwitchStatement.
///
/// # Algorithm
/// 1. Evaluate the discriminant once into a scratch register.
/// 2. Walk every `case label:` and emit a strict-equality compare
///    (`disc === label`) followed by `JUMP_IF_TRUE → case_body_pc`.
///    Patch the jump targets after we know each case body's pc.
/// 3. After all case probes, emit one unconditional `JUMP` to the
///    `default:` body when present, or to the switch end otherwise.
///    This implements the spec's two-pass `CaseSelector` evaluation:
///    cases run in source order, then `default` if no case matched.
/// 4. Compile every case body in source order, falling through into
///    the next on missing `break`. Each body's start pc is captured
///    so step 2's placeholders can be patched.
/// 5. Push a [`LoopFrame::switch_frame`] so `break` targets the
///    end of the switch and `continue` skips the frame entirely
///    (per §13.10.1).
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-switch-statement>
/// - <https://tc39.es/ecma262/#sec-runtime-semantics-caseclauseisselected>
pub(crate) fn compile_switch_statement(
    cx: &mut Compiler,
    s: &oxc_ast::ast::SwitchStatement<'_>,
) -> Result<Option<u16>, CompileError> {
    let span = (s.span.start, s.span.end);
    cx.emit_completion_reset(span);
    let disc_reg = compile_expr(cx, &s.discriminant, span)?;

    // §14.12.4 CaseBlockEvaluation completion: `V` starts empty
    // (observable as `undefined` for `eval`) and each executed clause's
    // non-empty statement-list value replaces it (`UpdateEmpty`). An
    // empty clause leaves it unchanged. Initialised before the selector
    // jumps so every entry path sees it.
    let completion_reg = cx.alloc_completion_reg(span);

    // Fresh lexical scope so per-case `let` bindings don't leak.
    cx.enter_scope(otter_bytecode::ScopeKind::Switch);
    // §14.12.3 / §14.2.3 — the CaseBlock instantiates its lexical
    // names (TDZ) and function declarations on entry, across every
    // clause and before any selector expression runs, so selectors
    // and early closures resolve to the block bindings.
    let saved_hoisted = cx.hoisted_function_names.clone();
    let case_stmts: Vec<&oxc_ast::ast::Statement<'_>> = s
        .cases
        .iter()
        .flat_map(|case| case.consequent.iter())
        .collect();
    let mut case_lex: Vec<(String, bool)> = Vec::new();
    for case in &s.cases {
        hoist_lexical_names(&case.consequent, &mut case_lex);
    }
    let (mut case_captured, nested_eval) = cx
        .capture
        .nested_refs_in_statements(case_stmts.iter().copied());
    if nested_eval {
        case_captured.extend(case_lex.iter().map(|(name, _)| name.clone()));
    }
    let case_checked = crate::switch_bindings::checked_lexical_names(&cx.capture, &s.cases);
    pre_declare_block_lexical_bindings(cx, &case_lex, &case_captured, &case_checked, span)?;
    hoist_function_declarations_from(cx, &case_stmts)?;
    cx.push_loop_frame(LoopFrame::switch_body());

    // Pass 1: emit selector comparisons for every non-default case.
    // The placeholders carry the target PC inside the JUMP_IF_TRUE
    // operand; we patch them once each body's pc is known.
    let mut case_jump_pcs: Vec<(usize, u32)> = Vec::with_capacity(s.cases.len());
    let mut default_idx: Option<usize> = None;
    for (idx, case) in s.cases.iter().enumerate() {
        let case_span = (case.span.start, case.span.end);
        match &case.test {
            Some(test) => {
                let mark = cx.scratch;
                let cmp_reg = cx.alloc_scratch();
                let (op, selector) = if let Some(integer) = crate::expr::integer_immediate(test) {
                    (Op::EqualImm, Operand::Imm32(integer))
                } else {
                    (
                        Op::Equal,
                        Operand::Register(compile_expr(cx, test, case_span)?),
                    )
                };
                cx.emit(
                    op,
                    [
                        Operand::Register(cmp_reg),
                        Operand::Register(disc_reg),
                        selector,
                    ],
                    case_span,
                );
                let placeholder =
                    cx.emit_branch_placeholder(Op::JumpIfTrue, Some(cmp_reg), case_span);
                case_jump_pcs.push((idx, placeholder));
                cx.reset_scratch(mark);
            }
            None => {
                if default_idx.is_some() {
                    return Err(CompileError::Unsupported {
                        node: "SwitchStatement: multiple default clauses".to_string(),
                        span: case_span,
                    });
                }
                default_idx = Some(idx);
            }
        }
    }
    // Fall-through after all case probes — jump to default body if
    // present, else to the end of the switch.
    let default_jump = cx.emit_branch_placeholder(Op::Jump, None, span);

    // Pass 2: compile each case body in source order.
    let mut case_body_pcs: Vec<u32> = Vec::with_capacity(s.cases.len());
    for case in s.cases.iter() {
        let body_pc = cx.next_pc();
        case_body_pcs.push(body_pc);
        for inner in case.consequent.iter() {
            // UpdateEmpty — only a non-empty statement completion
            // overwrites `V`; declarations / empty statements (which
            // return `None`) leave the previous clause value in place.
            if let Some(sub) = compile_statement(cx, inner)? {
                cx.store_completion(completion_reg, sub, span);
            }
        }
    }
    let switch_end_pc = cx.next_pc();

    // Patch case selector jumps to their body pc.
    for (idx, placeholder) in case_jump_pcs {
        cx.patch_branch(placeholder, case_body_pcs[idx]);
    }
    // Patch the post-probe fall-through jump.
    match default_idx {
        Some(idx) => cx.patch_branch(default_jump, case_body_pcs[idx]),
        None => cx.patch_branch(default_jump, switch_end_pc),
    }

    // Patch every `break` inside the switch to land at the end.
    let frame = cx.loops.pop().expect("switch frame disappeared");
    for pc in frame.break_patches {
        cx.patch_branch_to_here(pc);
    }
    debug_assert!(
        frame.continue_patches.is_empty(),
        "switch frames must not collect continue patches"
    );
    cx.exit_scope();
    cx.hoisted_function_names = saved_hoisted;
    Ok(completion_reg)
}

/// Lower `label: stmt` per ECMA-262 §14.13.
///
/// Foundation supports labels on iteration statements and `switch`
/// only — every other shape (block-statement label, function
/// declaration, etc.) is theoretically valid spec-wise but the
/// foundation keeps the surface tight. Adding the missing shapes is
/// purely a matter of stamping the label onto a fresh
/// [`LoopFrame::switch_frame`]-style entry and patching break
/// targets at scope close.
///
/// The label is attached to the enclosed statement by injecting it
/// into the loop / switch frame the inner statement pushes. We
/// detect the label site, stash the name in the next-pushed
/// frame, and recurse into the body — the inner compile_*
/// helpers consult `cx.loops.last()` already, so the label is
/// visible to nested `break label;` / `continue label;`.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-labelled-statements>
pub(crate) fn compile_labeled_statement(
    cx: &mut Compiler,
    s: &oxc_ast::ast::LabeledStatement<'_>,
) -> Result<Option<u16>, CompileError> {
    let span = (s.span.start, s.span.end);
    cx.emit_completion_reset(span);
    let label = s.label.name.as_str().to_string();
    // Reject duplicate labels in the enclosing chain — §14.13.1
    // early error.
    if cx
        .loops
        .iter()
        .any(|f| f.label.as_deref() == Some(label.as_str()))
    {
        return Err(CompileError::Unsupported {
            node: format!("LabeledStatement: duplicate label `{label}` in enclosing chain"),
            span,
        });
    }
    // §14.13.4 — labels may wrap any Statement. Three cases:
    //
    // 1. The body is a loop / switch: stash the label as
    //    `pending_label`; the loop's frame consumes it on push.
    // 2. The body is a Block / If / Try / etc.: push a synthetic
    //    "labeled-block" frame so `break label;` from the body
    //    can branch past the block. `continue label;` is a
    //    SyntaxError for non-iteration labels per §13.8.1
    //    (foundation surfaces it at runtime via the loop walk).
    // 3. The body is a plain statement (`a: 1`): nothing to do
    //    after compiling the body.
    use oxc_ast::ast::Statement;
    let body_takes_loop_label = matches!(
        &s.body,
        Statement::ForStatement(_)
            | Statement::ForInStatement(_)
            | Statement::ForOfStatement(_)
            | Statement::WhileStatement(_)
            | Statement::DoWhileStatement(_)
            | Statement::SwitchStatement(_)
    );
    if body_takes_loop_label {
        let prev_pending = cx.pending_label.replace(label);
        let result = compile_statement(cx, &s.body);
        cx.pending_label = prev_pending;
        return result;
    }
    // Synthetic labeled block — push a non-loop frame so
    // `break label;` from inside the body has somewhere to land.
    let mut frame = LoopFrame::switch_body();
    frame.label = Some(label);
    cx.push_loop_frame(frame);
    let result = compile_statement(cx, &s.body);
    let frame = cx.loops.pop().expect("labeled-block frame");
    for pc in frame.break_patches {
        cx.patch_branch_to_here(pc);
    }
    let _ = span;
    result
}

/// Plain classes and named class exports initialize the same lexical binding.
fn compile_class_declaration(
    cx: &mut Compiler,
    class: &oxc_ast::ast::Class<'_>,
) -> Result<(), CompileError> {
    let span = (class.span.start, class.span.end);
    let name = class
        .id
        .as_ref()
        .ok_or(CompileError::Unsupported {
            node: "ClassDeclaration without name".to_string(),
            span,
        })?
        .name
        .as_str()
        .to_string();
    let class_reg = compile_class(cx, class, Some(&name))?;
    // §16.1.7 step 15 — script top-level class bindings live
    // on the realm's global declarative record.
    if cx.stack.len() == 1
        && cx.scopes.len() == 1
        && cx.lookup_in_current_scope(&name).is_none()
        && cx.script_global_lexicals.contains(&name)
    {
        let name_idx = cx.intern_string_constant(&name);
        cx.emit(
            Op::InitGlobalLex,
            [Operand::Register(class_reg), Operand::ConstIndex(name_idx)],
            span,
        );
        return Ok(());
    }
    // The lexical pre-pass may have already declared this
    // class name (TDZ) so inner functions could capture it.
    let storage = match cx.lookup_in_current_scope(&name) {
        Some(info) => info.storage,
        None => cx.declare_binding(&name, otter_bytecode::SlotKind::Let, span)?,
    };
    cx.emit_store_storage(class_reg, storage, span);
    cx.mark_initialized(&name);
    cx.emit_module_export_mirror(&name, class_reg, span);
    Ok(())
}

/// The scope owner has installed declarations before the statement runs.
/// A var without an initializer performs no assignment, including in a loop.
pub(crate) fn compile_variable_declaration(
    cx: &mut Compiler,
    decl: &oxc_ast::ast::VariableDeclaration<'_>,
) -> Result<(), CompileError> {
    let mode = if decl.kind.is_var() {
        BindingMode::Var
    } else {
        BindingMode::Initialize
    };
    for declarator in &decl.declarations {
        let span = (declarator.span.start, declarator.span.end);
        let name = match &declarator.id {
            oxc_ast::ast::BindingPattern::BindingIdentifier(id) => {
                let name = id.name.as_str();
                let hint = annotation_hint(cx, declarator.type_annotation.as_deref());
                cx.annotate_binding(name, hint);
                Some(name)
            }
            _ => None,
        };
        if declarator.init.is_none() {
            if name.is_none() {
                return Err(CompileError::Unsupported {
                    node: "destructuring requires an initializer".to_owned(),
                    span,
                });
            }
            if mode == BindingMode::Var {
                continue;
            }
        }
        bind_element(cx, &declarator.id, mode, span, |cx, destination| {
            if let Some(init) = &declarator.init {
                // A var initializer can read the previous value of its own
                // binding even after a short-circuit subexpression.
                let destination = destination.filter(|_| {
                    mode != BindingMode::Var
                        || name.is_none_or(|name| !cx.capture.references_in_range(name, span))
                });
                crate::expr::compile_expr_to(cx, init, name, destination, span)
            } else {
                let dst = destination.unwrap_or_else(|| cx.alloc_scratch());
                cx.emit(Op::LoadUndefined, [Operand::Register(dst)], span);
                Ok(dst)
            }
        })?;
    }
    Ok(())
}

fn compile_function_declaration(
    cx: &mut Compiler,
    f: &oxc_ast::ast::Function<'_>,
) -> Result<(), CompileError> {
    let span = (f.span.start, f.span.end);
    let name =
        f.id.as_ref()
            .ok_or(CompileError::Unsupported {
                node: "FunctionDeclaration without name".to_string(),
                span,
            })?
            .name
            .as_str()
            .to_string();
    // §10.2.11 step 30 — top-level function declarations
    // were hoisted at scope entry by
    // `hoist_function_declarations`. Skip the source-position
    // re-emit when the name was hoisted; otherwise (nested
    // block declaration in strict mode) fall through to the
    // ordinary block-scoped binding path.
    if cx.hoisted_function_names.contains(&name) {
        // §B.3.3 — a sloppy block-level declaration's source
        // position also updates the variable-scope binding
        // (and the global own property for script bodies)
        // with the block binding's current value.
        if let Some(&(var_target, global_mirror)) = cx.annex_b_var_targets.get(&name)
            && cx.annex_b_eligible_spans.contains(&f.span.start)
            && let Some(info) = cx.lookup_binding(&name)
            && var_target != Some(crate::compiler::VarTarget::Own(info.storage))
        {
            let tmp = cx.alloc_scratch();
            cx.emit_load_storage(tmp, info.storage, span);
            if let Some(var_target) = var_target {
                cx.emit_var_target_store(tmp, &name, var_target, span);
            }
            if global_mirror {
                let name_idx = cx.intern_string_constant(&name);
                cx.emit(
                    Op::DefineGlobalVar,
                    [Operand::ConstIndex(name_idx), Operand::Register(tmp)],
                    span,
                );
            }
        }
        return Ok(());
    }
    // §B.3.2 / §B.3.3 web-compat — in sloppy mode a nested
    // function declaration whose name collides with an
    // existing binding in the same scope reuses that binding
    // rather than redeclaring. The binding exists before the
    // body compiles, so a recursive reference resolves to it.
    //
    // <https://tc39.es/ecma262/#sec-block-level-function-declarations-web-legacy-compatibility-semantics>
    let storage = match cx.lookup_in_current_scope(&name) {
        Some(info) => info.storage,
        None => cx.declare_binding(&name, otter_bytecode::SlotKind::FunctionDecl, span)?,
    };
    cx.mark_initialized(&name);
    cx.next_fn_declaration = true;
    let record = compile_function_full(
        cx,
        &name,
        &f.params,
        &f.body,
        span,
        f.r#async,
        f.generator,
        false,
    )?;
    let tmp = cx.alloc_scratch();
    emit_make_callable(cx, tmp, &record, span);
    cx.emit_store_storage(tmp, storage, span);
    // §B.3.2 — `if (x) function f(){}` single-statement
    // declarations sync the var-scope extension exactly like
    // block-level declarations.
    if let Some(&(var_target, global_mirror)) = cx.annex_b_var_targets.get(&name)
        && cx.annex_b_eligible_spans.contains(&f.span.start)
    {
        if let Some(var_target) = var_target
            && var_target != crate::compiler::VarTarget::Own(storage)
        {
            cx.emit_var_target_store(tmp, &name, var_target, span);
        }
        if global_mirror {
            let name_idx = cx.intern_string_constant(&name);
            cx.emit(
                Op::DefineGlobalVar,
                [Operand::ConstIndex(name_idx), Operand::Register(tmp)],
                span,
            );
        }
    }
    cx.emit_module_export_mirror(&name, tmp, span);
    Ok(())
}
