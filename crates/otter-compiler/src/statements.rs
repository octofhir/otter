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
//! - One script or eval register carries the last non-empty statement
//!   result. Branches need no values copied back after their bodies.
//! - Per-statement temporaries end at the statement. Active scopes retain
//!   the registers needed for declarations and contexts.
//! - Switch lexical references across clauses use checked context storage;
//!   an unrelated clause entry cannot bypass their TDZ.
//! - Switch selectors share temporary register space. Their result dies at
//!   the conditional jump; the discriminant and case bindings stay live.
//!
//! # See also
//! - `for_loops` and `try_catch`

use crate::control::TargetKind;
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

/// §B.3.2 gives an unbraced sloppy function declaration its own block.
/// Use regular block instantiation, including the source-position Annex B store.
fn compile_if_branch_statement(
    cx: &mut Compiler,
    stmt: &Statement<'_>,
) -> Result<(), CompileError> {
    if let Statement::FunctionDeclaration(f) = stmt
        && !f.declare
        && !cx.is_strict
    {
        return compile_block_body(
            cx,
            std::slice::from_ref(stmt),
            otter_bytecode::ScopeKind::Block,
            (f.span.start, f.span.end),
        );
    }
    compile_statement(cx, stmt)
}

/// A chain of labels denotes one target, including for a labelled continue.
/// A label on a non-loop does not intercept a bare break.
pub(crate) fn compile_statement(
    cx: &mut Compiler,
    mut stmt: &Statement<'_>,
) -> Result<(), CompileError> {
    let mark = cx.scratch;
    let mut labels = Vec::new();
    while let Statement::LabeledStatement(l) = stmt {
        labels.push(l.label.name.to_string());
        stmt = &l.body;
    }
    let kind = match stmt {
        Statement::ForOfStatement(_) => Some(TargetKind::ForOf),
        Statement::ForInStatement(_)
        | Statement::ForStatement(_)
        | Statement::WhileStatement(_)
        | Statement::DoWhileStatement(_) => Some(TargetKind::Loop),
        Statement::SwitchStatement(_) => Some(TargetKind::Switch),
        _ if !labels.is_empty() => Some(TargetKind::Label),
        _ => None,
    };
    if let Some(kind) = kind {
        cx.enter_target(kind, labels);
    }
    let result = compile_statement_body(cx, stmt);
    if matches!(kind, Some(TargetKind::Label | TargetKind::Switch)) {
        cx.leave_target(None);
    }
    cx.reset_scratch(mark);
    result
}

fn compile_statement_body(cx: &mut Compiler, stmt: &Statement<'_>) -> Result<(), CompileError> {
    if is_erased_ts_statement(stmt) {
        return Ok(());
    }
    if let Some((node, span)) = rejected_ts_statement(stmt) {
        return Err(CompileError::TypeScriptUnsupported {
            node: node.to_string(),
            span,
        });
    }
    match stmt {
        Statement::EmptyStatement(_) => Ok(()),

        Statement::ExpressionStatement(es) => {
            let span = (es.span.start, es.span.end);
            if let Some(dst) = cx.completion_reg {
                crate::expr::compile_expr_to(cx, &es.expression, None, Some(dst), span)?;
                Ok(())
            } else {
                compile_effect(cx, &es.expression, span)
            }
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
            Ok(())
        }

        Statement::IfStatement(s) => {
            let span = (s.span.start, s.span.end);
            cx.emit_completion_reset(span);
            let alternate = crate::expr::compile_condition(cx, &s.test, false, span)?;
            compile_if_branch_statement(cx, &s.consequent)?;
            if let Some(other) = &s.alternate {
                let end = cx.emit_branch_placeholder(Op::Jump, None, span);
                cx.bind_here(alternate);
                compile_if_branch_statement(cx, other)?;
                cx.patch_branch_to_here(end);
            } else {
                cx.bind_here(alternate);
            }
            Ok(())
        }
        Statement::WhileStatement(s) => {
            let span = (s.span.start, s.span.end);
            cx.emit_completion_reset(span);
            compile_test_loop(cx, Some(&s.test), &s.body, None, None, span)
        }
        Statement::DoWhileStatement(s) => {
            let span = (s.span.start, s.span.end);
            cx.emit_completion_reset(span);
            let top = cx.next_pc();
            compile_statement(cx, &s.body)?;
            let test = cx.next_pc();
            for edge in crate::expr::compile_condition(cx, &s.test, true, span)? {
                cx.patch_branch(edge, top);
            }
            cx.leave_target(Some(test));
            Ok(())
        }
        Statement::ForStatement(s) => compile_for_statement(cx, s),
        Statement::ForOfStatement(s) => compile_for_of_statement(cx, s),
        Statement::BreakStatement(s) => cx.emit_loop_jump(
            s.label.as_ref().map(|id| id.name.as_str()),
            false,
            (s.span.start, s.span.end),
        ),
        Statement::ContinueStatement(s) => cx.emit_loop_jump(
            s.label.as_ref().map(|id| id.name.as_str()),
            true,
            (s.span.start, s.span.end),
        ),

        Statement::FunctionDeclaration(f) => {
            sync_annex_b_function(cx, f);
            Ok(())
        }

        Statement::ReturnStatement(r) => {
            let span = (r.span.start, r.span.end);
            match &r.argument {
                Some(arg) if !cx.in_protected_range() && !cx.is_async_generator => {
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
            Ok(())
        }

        Statement::ClassDeclaration(class) => {
            compile_class_declaration(cx, class)?;
            Ok(())
        }

        Statement::ThrowStatement(s) => {
            let span = (s.span.start, s.span.end);
            let reg = compile_expr(cx, &s.argument, span)?;
            cx.emit(Op::Throw, [Operand::Register(reg)], span);
            Ok(())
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
            Ok(())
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
                Declaration::FunctionDeclaration(f) => sync_annex_b_function(cx, f),
                Declaration::ClassDeclaration(c) => compile_class_declaration(cx, c)?,
                _ => {
                    return Err(CompileError::Unsupported {
                        node: "non-runtime export declaration".into(),
                        span,
                    });
                }
            }
            Ok(())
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
            Ok(())
        }
        Statement::ExportFromDeclaration(decl) => {
            if cx.module_state.is_none() {
                return Err(CompileError::Unsupported {
                    node: "export from outside ES-module fragment".into(),
                    span: (decl.span.start, decl.span.end),
                });
            }
            Ok(())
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
                // The module link phase installs named and anonymous functions.
                oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(_) => {
                    return Ok(());
                }
                oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(c)
                    if c.id.is_some() =>
                {
                    compile_class_declaration(cx, c)?;
                    return Ok(());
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
            Ok(())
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
            Ok(())
        }

        Statement::WithStatement(w) => compile_with_statement(cx, w),

        Statement::SwitchStatement(s) => compile_switch_statement(cx, s),

        Statement::ForInStatement(s) => compile_for_in_statement(cx, s),

        Statement::DebuggerStatement(_) => Ok(()),

        other => Err(CompileError::Unsupported {
            node: stmt_kind_name(other).to_string(),
            span: stmt_span(other),
        }),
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

/// Dispatch to the first matching case. Selectors preserve source order,
/// including those after default. Each branch binds as its body begins.
pub(crate) fn compile_switch_statement(
    cx: &mut Compiler,
    s: &oxc_ast::ast::SwitchStatement<'_>,
) -> Result<(), CompileError> {
    let span = (s.span.start, s.span.end);
    cx.emit_completion_reset(span);
    let disc_reg = compile_expr(cx, &s.discriminant, span)?;

    // Fresh lexical scope so per-case `let` bindings don't leak.
    cx.enter_scope(otter_bytecode::ScopeKind::Switch);
    // §14.12.3 / §14.2.3 — the CaseBlock instantiates its lexical
    // names (TDZ) and function declarations on entry, across every
    // clause and before any selector expression runs, so selectors
    // and early closures resolve to the block bindings.
    let (declarations, case_checked) = crate::switch_bindings::declarations(&cx.capture, &s.cases);
    let case_lex = declarations.lexicals;
    let (mut case_captured, nested_eval) = cx
        .capture
        .nested_refs_in_statements(s.cases.iter().flat_map(|case| case.consequent.iter()));
    if nested_eval {
        case_captured.extend(case_lex.iter().map(|(name, _)| name.clone()));
    }
    pre_declare_block_lexical_bindings(cx, &case_lex, &case_captured, &case_checked, span)?;
    declarations.functions.instantiate(cx)?;
    let mut entries = Vec::with_capacity(s.cases.len());
    let mut default = None;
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
                entries.push(placeholder);
                cx.reset_scratch(mark);
            }
            None => {
                if default.replace(idx).is_some() {
                    return Err(CompileError::Unsupported {
                        node: "SwitchStatement: multiple default clauses".to_string(),
                        span: case_span,
                    });
                }
                entries.push(0);
            }
        }
    }
    let fallback = cx.emit_branch_placeholder(Op::Jump, None, span);
    if let Some(index) = default {
        entries[index] = fallback;
    }
    for (case, entry) in s.cases.iter().zip(entries) {
        cx.patch_branch_to_here(entry);
        for stmt in &case.consequent {
            compile_statement(cx, stmt)?;
        }
    }
    if default.is_none() {
        cx.patch_branch_to_here(fallback);
    }
    cx.exit_scope();
    Ok(())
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
        .as_str();
    let class_reg = compile_class(cx, class, Some(name))?;
    let binding = cx.lookup_in_current_scope(name);
    cx.initialize_declaration(name, binding, class_reg, span)
}

/// The scope owner has installed declarations before the statement runs.
/// A var without an initializer performs no assignment, including in a loop.
pub(crate) fn compile_variable_declaration(
    cx: &mut Compiler,
    decl: &oxc_ast::ast::VariableDeclaration<'_>,
) -> Result<(), CompileError> {
    let mode = BindingMode::declaration(decl.kind);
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
        Pattern::binding(&declarator.id, mode).initialize(cx, declarator.init.as_ref(), span)?;
    }
    Ok(())
}

/// All declaration closures were created on scope entry. Only an eligible
/// Annex B declaration also assigns the current binding at source position.
fn sync_annex_b_function(cx: &mut Compiler, f: &oxc_ast::ast::Function<'_>) {
    if !cx.annex_b_eligible_spans.contains(&f.span.start) {
        return;
    }
    let Some(id) = &f.id else { return };
    let name = id.name.as_str();
    let Some(&(target, mirror)) = cx.annex_b_var_targets.get(name) else {
        return;
    };
    let Some(info) = cx.lookup_binding(name) else {
        return;
    };
    if target == Some(crate::compiler::VarTarget::Own(info.storage)) {
        return;
    }
    let span = (f.span.start, f.span.end);
    let tmp = cx.alloc_scratch();
    cx.emit_load_storage(tmp, info.storage, span);
    if let Some(target) = target {
        cx.emit_var_target_store(tmp, name, target, span);
    }
    if mirror {
        let index = cx.intern_string_constant(name);
        cx.emit(
            Op::DefineGlobalVar,
            [Operand::ConstIndex(index), Operand::Register(tmp)],
            span,
        );
    }
}
