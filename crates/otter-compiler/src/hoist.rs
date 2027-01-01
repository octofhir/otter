//! Instantiate the declarations collected during capture.
//!
//! # Contents
//! - [Declarations] emits var, lexical and hoisted function bindings.
//! - [instantiate_switch] selects storage for cross-clause references.
//! - [pre_declare_annex_b_functions] binds eligible web-legacy sites.
//!
//! # Invariants
//! - Only the direct list contributes lexical names and hoistable functions.
//!   Nested statements contribute vars to the enclosing variable environment.
//! - Last declaration wins. Bind every surviving name before compiling a
//!   body so sibling functions can refer to each other in either order.
//! - Declarations need no initializing stores: register-backed `var`
//!   bindings inherit the VM register-window initialization to `undefined`,
//!   and a context slot starts as `undefined` or the TDZ hole according to
//!   its descriptor kind when `CreateContext` allocates the scope.
//! - Declarations land in the innermost scope, which is the scope being
//!   instantiated.
//! - Cross-clause switch bindings use hole-bearing context slots; private
//!   clause bindings retain register storage when nothing else observes them.
//!
//! # See also
//! - [crate::capture] records the declaration order and surviving functions.

use crate::*;
use oxc_ast::ast::BindingPattern;

use crate::capture::{Declarations, Lexical, function_at};

/// Visit BoundNames (§8.2.1) in declaration order and report ContainsExpression
/// (§15.1.2). A default or computed key must never short-circuit later names.
pub(crate) fn for_each_bound_identifier<'r>(
    pattern: &'r BindingPattern<'_>,
    emit: &mut impl FnMut(&'r str, oxc_span::Span),
) -> bool {
    let mut expressions = false;
    match pattern {
        BindingPattern::BindingIdentifier(id) => emit(id.name.as_str(), id.span),
        BindingPattern::AssignmentPattern(default) => {
            for_each_bound_identifier(&default.left, emit);
            expressions = true;
        }
        BindingPattern::ArrayPattern(array) => {
            for item in array.elements.iter().flatten() {
                expressions |= for_each_bound_identifier(item, emit);
            }
            if let Some(rest) = &array.rest {
                expressions |= for_each_bound_identifier(&rest.argument, emit);
            }
        }
        BindingPattern::ObjectPattern(object) => {
            for prop in &object.properties {
                expressions |= prop.computed;
                expressions |= for_each_bound_identifier(&prop.value, emit);
            }
            if let Some(rest) = &object.rest {
                expressions |= for_each_bound_identifier(&rest.argument, emit);
            }
        }
    }
    expressions
}

pub(crate) fn collect_pattern_var_names(pattern: &BindingPattern<'_>, out: &mut Vec<String>) {
    for_each_bound_identifier(pattern, &mut |name, _| out.push(name.to_owned()));
}

/// Pre-declare each hoisted `var` name on the current (variable) scope per
/// §10.2.11 FunctionDeclarationInstantiation step 28: bind to
/// `undefined` with `[[Mutable]]`, no TDZ. Register-backed bindings need no
/// bytecode store because every fresh VM register window is already filled
/// with `undefined`; a slot starts as `undefined` when its context is
/// created. Names already bound in the scope (formal parameters of a simple
/// parameter list, `arguments`) are skipped — §10.2.11 step 27.
pub(crate) fn pre_declare_var_bindings(
    cx: &mut Compiler,
    declarations: &Declarations,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let unit = Rc::clone(&cx.capture);
    let mut undefined = None;
    for var in &declarations.vars {
        let name = unit.name(var.name);
        if cx.lookup_in_current_scope(name).is_some() {
            continue;
        }
        cx.declare_binding(name, otter_bytecode::SlotKind::Var, span)?;
        cx.mark_initialized(name);
        // Missing module slots denote the TDZ. Publish each exported var
        // once, even across multiple declarations, during instantiation.
        if cx
            .scopes
            .last()
            .is_some_and(|scope| scope.kind == otter_bytecode::ScopeKind::Module)
            && cx
                .module_state
                .as_ref()
                .is_some_and(|state| state.exported_names.contains(name))
        {
            let value = *undefined.get_or_insert_with(|| {
                let dst = cx.alloc_scratch();
                cx.emit(Op::LoadUndefined, [Operand::Register(dst)], span);
                dst
            });
            cx.emit_store_property(0, name, value, span);
        }
    }
    Ok(())
}

/// Allocate lexical bindings in source order. Each starts in its TDZ.
pub(crate) fn pre_declare_lexical_bindings(
    cx: &mut Compiler,
    names: &[Lexical],
    span: (u32, u32),
) -> Result<(), CompileError> {
    let unit = Rc::clone(&cx.capture);
    for binding in names {
        let name = unit.name(binding.name);
        cx.declare_binding(name, lexical_kind(binding.constant), span)?;
    }
    Ok(())
}

/// Descriptor kind of a `let` (or class declaration) / `const` binding.
pub(crate) fn lexical_kind(is_const: bool) -> otter_bytecode::SlotKind {
    if is_const {
        otter_bytecode::SlotKind::Const
    } else {
        otter_bytecode::SlotKind::Let
    }
}

/// All clauses share a lexical scope. A name visible from another clause
/// needs a hole, since control can skip its initializer. Query the two
/// disjoint ranges once per declaration, even in a large switch.
pub(crate) fn instantiate_switch(
    cx: &mut Compiler,
    cases: &[oxc_ast::ast::SwitchCase<'_>],
    span: (u32, u32),
) -> Result<(), CompileError> {
    let (Some(first), Some(last)) = (cases.first(), cases.last()) else {
        return Ok(());
    };
    let unit = Rc::clone(&cx.capture);
    let declarations = unit.switch_declarations(cases);
    for binding in &declarations.lexicals {
        let case = &cases[binding.clause as usize];
        let name = unit.name(binding.name);
        let checked = cx.captured_names.contains(name)
            || unit.references_in_range(name, (first.span.start, case.span.start))
            || unit.references_in_range(name, (case.span.end, last.span.end));
        cx.declare_storage(name, lexical_kind(binding.constant), span, checked, None)?;
    }
    declarations.instantiate_from(cx, |clause, index| &cases[clause].consequent[index])
}

/// §14.2.3 — lower a statement list as a Block: enter a scope of `kind`,
/// instantiate its lexical and function declarations, then compile the
/// statements.
pub(crate) fn compile_block_body(
    cx: &mut Compiler,
    stmts: &[Statement<'_>],
    kind: otter_bytecode::ScopeKind,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let mark = cx.scratch;
    cx.enter_scope(kind);
    let unit = Rc::clone(&cx.capture);
    let result = compile_block_statements(cx, stmts, unit.declarations(stmts), span);
    cx.exit_scope();
    cx.reset_scratch(mark);
    result
}

/// Instantiate a block's declarations into the current scope and compile
/// its statements.
pub(crate) fn compile_block_statements(
    cx: &mut Compiler,
    stmts: &[Statement<'_>],
    declarations: &Declarations,
    span: (u32, u32),
) -> Result<(), CompileError> {
    pre_declare_lexical_bindings(cx, &declarations.lexicals, span)?;
    declarations.instantiate(cx, stmts)?;
    for stmt in stmts {
        compile_statement(cx, stmt)?;
    }
    Ok(())
}

impl Declarations {
    pub(crate) fn instantiate(
        &self,
        cx: &mut Compiler,
        stmts: &[Statement<'_>],
    ) -> Result<(), CompileError> {
        self.instantiate_from(cx, |_, index| &stmts[index])
    }

    /// Allocate all sibling destinations before lowering any closure.
    /// The capture walk already resolved last-declaration wins.
    fn instantiate_from<'s, 'a: 's>(
        &self,
        cx: &mut Compiler,
        statement: impl Fn(usize, usize) -> &'s Statement<'a>,
    ) -> Result<(), CompileError> {
        use crate::compiler::VarTarget;
        if self.functions.is_empty() {
            return Ok(());
        }
        let unit = Rc::clone(&cx.capture);
        let mut pending = Vec::with_capacity(self.functions.len());
        let mut default = None;
        let top = cx.stack.len() == 1 && cx.scopes.len() == 1;
        for site in &self.functions {
            let f = function_at(statement(site.clause as usize, site.statement as usize))
                .expect("function site belongs to its analyzed statement list");
            let Some(id) = site.name else {
                default = Some(f);
                continue;
            };
            let name = unit.name(id);
            let span = (f.span.start, f.span.end);
            let target = if top && cx.script_global_vars.contains(name) {
                None
            } else if let Some(eval) = crate::entry::eval_var_function_target(cx, name) {
                Some(eval)
            } else {
                let storage = match cx.lookup_in_current_scope(name) {
                    Some(info) => info.storage,
                    None => {
                        let storage =
                            cx.declare_binding(name, otter_bytecode::SlotKind::FunctionDecl, span)?;
                        cx.mark_initialized(name);
                        storage
                    }
                };
                Some(VarTarget::Own(storage))
            };
            pending.push((name, f, target));
        }

        for (name, f, target) in pending {
            let span = (f.span.start, f.span.end);
            let record = compile_function(cx, name, f, FunctionKind::Declaration)?;
            let mark = cx.scratch;
            let tmp = cx.alloc_scratch();
            emit_make_callable(cx, tmp, &record, span);
            if let Some(target) = target {
                cx.emit_var_target_store(tmp, name, target, span);
                if matches!(target, VarTarget::Own(_))
                    && top
                    && cx.module_state.is_none()
                    && !cx.suppress_global_mirror
                {
                    let index = cx.module.intern_name(name);
                    cx.emit(
                        Op::DefineGlobalVar,
                        [Operand::ConstIndex(index), Operand::Register(tmp)],
                        span,
                    );
                }
            } else {
                let index = cx.module.intern_name(name);
                let deletable = i32::from(cx.in_eval);
                cx.emit(
                    Op::DefineGlobalFunction,
                    [
                        Operand::ConstIndex(index),
                        Operand::Register(tmp),
                        Operand::Imm32(deletable),
                    ],
                    span,
                );
            }
            cx.emit_module_export_mirror(name, tmp, span);
            cx.reset_scratch(mark);
        }

        // An anonymous default has no local name. The link phase must
        // still publish its closure before evaluation starts.
        if let Some(f) = default {
            let span = (f.span.start, f.span.end);
            let record = compile_function(
                cx,
                "default",
                f,
                FunctionKind::Expression {
                    self_binding: false,
                },
            )?;
            let mark = cx.scratch;
            let tmp = cx.alloc_scratch();
            emit_make_callable(cx, tmp, &record, span);
            cx.emit_module_export_default_mirror(tmp, span);
            cx.reset_scratch(mark);
        }
        Ok(())
    }
}

/// §B.3.3.1/2/3 — pre-declare the sloppy-mode var-scope extension for
/// block-level function declarations. Candidates get an initialized
/// (`undefined`) binding in the current variable scope at
/// instantiation time. Body lexicals always block candidates. In
/// functions the formal names and `arguments` also block them.
pub(crate) fn pre_declare_annex_b_functions(
    cx: &mut Compiler,
    declarations: &Declarations,
    span: (u32, u32),
) -> Result<(), CompileError> {
    if cx.is_strict || declarations.annex.is_empty() {
        return Ok(());
    }
    let unit = Rc::clone(&cx.capture);
    let global_mirror =
        cx.stack.len() == 1 && cx.module_state.is_none() && !cx.suppress_global_mirror;
    for &(id, position) in &declarations.annex {
        let name = unit.name(id);
        cx.annex_b_eligible_spans.insert(position);
        if cx.annex_b_var_targets.contains_key(name) {
            continue;
        }
        let name = name.to_owned();
        // §B.3.2.3 — a caller binding between a direct eval and its
        // variable scope blocks the extension.
        if cx.stack.len() == 1 && cx.in_eval && crate::entry::eval_annex_b_blocked(cx, &name) {
            continue;
        }
        // A sloppy direct eval in a function: the variable scope is the
        // caller's (§B.3.2.3 — a missing binding is created deletable).
        if let Some(target) = crate::entry::eval_var_declaration_target(cx, &name, span) {
            cx.annex_b_var_targets.insert(name, (Some(target), false));
            continue;
        }
        match cx.lookup_in_current_scope(&name) {
            Some(info) => {
                cx.annex_b_var_targets.insert(
                    name,
                    (
                        Some(crate::compiler::VarTarget::Own(info.storage)),
                        global_mirror,
                    ),
                );
            }
            None if global_mirror => {
                // Script / sloppy-eval bodies: the var extension IS
                // the global own property. §B.3.3.2 script bindings are
                // non-configurable; §B.3.3.3 eval bindings are deletable.
                let configurable = i32::from(cx.in_eval);
                let name_idx = cx.module.intern_name(&name);
                cx.emit(
                    Op::DeclareGlobalVar,
                    [Operand::ConstIndex(name_idx), Operand::Imm32(configurable)],
                    span,
                );
                cx.annex_b_var_targets.insert(name, (None, true));
            }
            None => {
                let storage = cx.declare_binding(&name, otter_bytecode::SlotKind::Var, span)?;
                cx.mark_initialized(&name);
                cx.annex_b_var_targets.insert(
                    name,
                    (Some(crate::compiler::VarTarget::Own(storage)), false),
                );
            }
        }
    }
    Ok(())
}
