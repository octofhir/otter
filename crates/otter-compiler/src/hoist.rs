//! Declaration hoisting and lightweight pre-pass helpers.
//!
//! # Contents
//! - [Declarations] collects var, lexical and function declarations together
//! - function declaration pre-emission
//! - Annex B declaration instantiation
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
//! - `entry` and `statements`

use crate::*;
use oxc_ast::ast::BindingPattern;

/// A direct statement list. Function syntax stays borrowed until every
/// binding in this scope has been assigned its final storage.
#[derive(Default)]
pub(crate) struct Declarations<'s, 'a> {
    pub(crate) vars: Vec<String>,
    pub(crate) lexicals: Vec<(String, bool)>,
    pub(crate) functions: HoistedFunctions<'s, 'a>,
}

#[derive(Default)]
pub(crate) struct HoistedFunctions<'s, 'a> {
    last: HashMap<&'s str, usize>,
    named: Vec<(&'s str, &'s oxc_ast::ast::Function<'a>)>,
    default: Option<&'s oxc_ast::ast::Function<'a>>,
}

impl<'s, 'a: 's> Declarations<'s, 'a> {
    /// Variable environment. Recurse only for var-scoped names.
    pub(crate) fn body(stmts: &'s [Statement<'a>]) -> Self {
        let mut result = Self::default();
        for stmt in stmts {
            result.record(stmt, true);
        }
        result
    }

    /// A block or one more switch clause in the current lexical environment.
    pub(crate) fn block(&mut self, stmts: &'s [Statement<'a>]) {
        for stmt in stmts {
            self.record(stmt, false);
        }
    }

    fn record(&mut self, stmt: &'s Statement<'a>, variable_scope: bool) {
        use oxc_ast::ast::{Declaration, ExportDefaultDeclarationKind};
        let mut direct = stmt;
        while let Statement::LabeledStatement(label) = direct {
            direct = &label.body;
        }
        let function = match direct {
            Statement::FunctionDeclaration(f) => Some(&**f),
            Statement::ExportDeclaration(export) => match &export.declaration {
                Declaration::FunctionDeclaration(f) => Some(&**f),
                _ => None,
            },
            Statement::ExportDefaultDeclaration(export) => match &export.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => Some(&**f),
                _ => None,
            },
            _ => None,
        };
        if let Some(f) = function {
            if f.declare {
                return;
            }
            if let Some(id) = &f.id {
                let name = id.name.as_str();
                self.functions.last.insert(name, self.functions.named.len());
                self.functions.named.push((name, f));
                if variable_scope && matches!(direct, Statement::FunctionDeclaration(_)) {
                    self.vars.push(name.to_owned());
                }
            } else if matches!(direct, Statement::ExportDefaultDeclaration(_)) {
                self.functions.default = Some(f);
            }
            return;
        }
        if variable_scope {
            collect_vars(stmt, &mut self.vars);
        }
        collect_lexical(stmt, &mut self.lexicals);
    }
}

/// Nested functions are lexical in their own block. Annex B eligibility
/// is decided by pre_declare_annex_b_functions.
fn hoist_var_names_nested<'a>(stmts: &[Statement<'a>], out: &mut Vec<String>) {
    for stmt in stmts {
        collect_vars(stmt, out);
    }
}

fn collect_vars<'a>(stmt: &Statement<'a>, out: &mut Vec<String>) {
    match stmt {
        Statement::VariableDeclaration(d)
            if matches!(d.kind, oxc_ast::ast::VariableDeclarationKind::Var) =>
        {
            for declarator in d.declarations.iter() {
                collect_pattern_var_names(&declarator.id, out);
            }
        }
        // §16.2.3.7 ExportEntry — `export var x` shares the
        // module's `var`-hoisted scope: the name must be
        // pre-declared at the module-init top, exactly as for a
        // bare `var x`. Module instantiation publishes undefined.
        Statement::ExportDeclaration(decl) => {
            if let oxc_ast::ast::Declaration::VariableDeclaration(v) = &decl.declaration
                && matches!(v.kind, oxc_ast::ast::VariableDeclarationKind::Var)
            {
                for declarator in v.declarations.iter() {
                    collect_pattern_var_names(&declarator.id, out);
                }
            }
        }
        Statement::BlockStatement(b) => hoist_var_names_nested(&b.body, out),
        Statement::IfStatement(s) => {
            collect_vars(&s.consequent, out);
            if let Some(alt) = &s.alternate {
                collect_vars(alt, out);
            }
        }
        Statement::WhileStatement(s) => collect_vars(&s.body, out),
        Statement::DoWhileStatement(s) => collect_vars(&s.body, out),
        Statement::ForStatement(s) => {
            if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(d)) = &s.init
                && matches!(d.kind, oxc_ast::ast::VariableDeclarationKind::Var)
            {
                for declarator in d.declarations.iter() {
                    collect_pattern_var_names(&declarator.id, out);
                }
            }
            collect_vars(&s.body, out);
        }
        Statement::ForInStatement(s) => {
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(d) = &s.left
                && matches!(d.kind, oxc_ast::ast::VariableDeclarationKind::Var)
            {
                for declarator in d.declarations.iter() {
                    collect_pattern_var_names(&declarator.id, out);
                }
            }
            collect_vars(&s.body, out);
        }
        Statement::ForOfStatement(s) => {
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(d) = &s.left
                && matches!(d.kind, oxc_ast::ast::VariableDeclarationKind::Var)
            {
                for declarator in d.declarations.iter() {
                    collect_pattern_var_names(&declarator.id, out);
                }
            }
            collect_vars(&s.body, out);
        }
        Statement::SwitchStatement(s) => {
            for case in s.cases.iter() {
                hoist_var_names_nested(&case.consequent, out);
            }
        }
        Statement::TryStatement(s) => {
            hoist_var_names_nested(&s.block.body, out);
            if let Some(handler) = &s.handler {
                hoist_var_names_nested(&handler.body.body, out);
            }
            if let Some(finalizer) = &s.finalizer {
                hoist_var_names_nested(&finalizer.body, out);
            }
        }
        Statement::LabeledStatement(s) => collect_vars(&s.body, out),
        // §14.11 — `with (expr) stmt` does not open a var scope; its
        // body's `var` declarations hoist to the enclosing function /
        // script scope like any other nested statement.
        Statement::WithStatement(s) => collect_vars(&s.body, out),
        // `function`, `class`, plain expressions, etc. — none
        // contribute var-declared names to this scope.
        _ => {}
    }
}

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
    names: &[String],
    span: (u32, u32),
) -> Result<(), CompileError> {
    let mut undefined = None;
    for name in names {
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

fn collect_lexical(stmt: &Statement<'_>, out: &mut Vec<(String, bool)>) {
    match stmt {
        Statement::VariableDeclaration(d) if !d.kind.is_var() => {
            collect_lexical_var_names(d, out);
        }
        Statement::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.push((id.name.as_str().to_string(), false));
            }
        }
        // §16.2.3.7 — `export let x` / `export const x` /
        // `export class C` introduce a fresh module-scope
        // lexical binding that must be pre-declared in TDZ
        // before module-init runs, just like any other
        // top-level lexical name. `export function` is
        // handled by [`HoistedFunctions`].
        //
        // `export var x` is a `var`-scoped binding picked up
        // by [`collect_vars`]; we explicitly skip
        // it here so the name doesn't end up double-bound.
        Statement::ExportDeclaration(decl) => match &decl.declaration {
            oxc_ast::ast::Declaration::VariableDeclaration(v) if !v.kind.is_var() => {
                collect_lexical_var_names(v, out);
            }
            oxc_ast::ast::Declaration::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    out.push((id.name.as_str().to_string(), false));
                }
            }
            _ => {}
        },
        Statement::ExportDefaultDeclaration(decl) => {
            if let oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(c) =
                &decl.declaration
                && let Some(id) = &c.id
            {
                out.push((id.name.as_str().to_owned(), false));
            }
        }
        // Don't recurse into blocks / control-flow constructs:
        // those declarations belong to the inner block scope,
        // not the enclosing function / module body.
        _ => {}
    }
}

/// Include destructured bindings in the same TDZ as plain declarations.
pub(crate) fn collect_lexical_var_names(
    d: &oxc_ast::ast::VariableDeclaration<'_>,
    out: &mut Vec<(String, bool)>,
) {
    let is_const = !matches!(d.kind, oxc_ast::ast::VariableDeclarationKind::Let);
    for declarator in &d.declarations {
        for_each_bound_identifier(&declarator.id, &mut |name, _| {
            out.push((name.to_owned(), is_const))
        });
    }
}

/// Pre-declare each top-level lexical name from
/// [`collect_lexical`] so inner function declarations (which
/// hoist *above* the lexical declarations) can resolve their
/// captures. Bindings start in TDZ — a slot holds the hole from its
/// context's creation, a register is statically uninitialized — and the
/// source-level `let` / `const` / `class` arm flips them to initialized.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-functiondeclarationinstantiation>
///   step 33 (CreateMutableBinding for `let`, CreateImmutableBinding
///   for `const`).
pub(crate) fn pre_declare_lexical_bindings(
    cx: &mut Compiler,
    names: &[(String, bool)],
    span: (u32, u32),
) -> Result<(), CompileError> {
    for (name, is_const) in names {
        if cx.lookup_in_current_scope(name).is_some() {
            // Already pre-declared in this scope (a var-hoist clash is an
            // early error surfaced elsewhere).
            continue;
        }
        cx.declare_binding(name, lexical_kind(*is_const), span)?;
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

/// §14.2.3 BlockDeclarationInstantiation — pre-declare a block's
/// top-level lexical names (TDZ) at block entry, so case selectors,
/// closures, and statements textually before the declaration resolve
/// to the block binding instead of an outer same-named one. Only a
/// same-scope binding suppresses the declaration. A captured name takes a
/// slot of the block's context, which every entry into the block creates
/// afresh. A checked name takes the same storage so branch entry cannot turn
/// an uninitialized lexical binding into an ordinary register value.
pub(crate) fn pre_declare_block_lexical_bindings(
    cx: &mut Compiler,
    names: &[(String, bool)],
    captured_names: &crate::HashSet<String>,
    checked_names: &crate::HashSet<String>,
    span: (u32, u32),
) -> Result<(), CompileError> {
    for (name, is_const) in names {
        if cx.lookup_in_current_scope(name).is_some() {
            continue;
        }
        if checked_names.contains(name) {
            cx.declare_forced_slot(name, lexical_kind(*is_const), span)?;
        } else {
            let captured =
                captured_names.contains(name) || cx.captured_names.contains(name.as_str());
            cx.declare_binding_with_capture(name, lexical_kind(*is_const), span, captured)?;
        }
    }
    Ok(())
}

/// §14.2.3 — lower a statement list as a Block: enter a scope of `kind`,
/// instantiate its lexical and function declarations, then compile the
/// statements. Returns the last statement completion register.
pub(crate) fn compile_block_body(
    cx: &mut Compiler,
    stmts: &[Statement<'_>],
    kind: otter_bytecode::ScopeKind,
    span: (u32, u32),
) -> Result<Option<u16>, CompileError> {
    cx.enter_scope(kind);
    let result = compile_block_statements(cx, stmts, span);
    cx.exit_scope();
    result
}

/// Instantiate a block's declarations into the current scope and compile
/// its statements.
pub(crate) fn compile_block_statements(
    cx: &mut Compiler,
    stmts: &[Statement<'_>],
    span: (u32, u32),
) -> Result<Option<u16>, CompileError> {
    let mut declarations = Declarations::default();
    declarations.block(stmts);
    let block_lex = declarations.lexicals;
    let (mut block_captured, nested_eval) = cx.capture.nested_refs_in_statements(stmts);
    if nested_eval {
        block_captured.extend(block_lex.iter().map(|(name, _)| name.clone()));
    }
    pre_declare_block_lexical_bindings(cx, &block_lex, &block_captured, &HashSet::default(), span)?;
    declarations.functions.instantiate(cx)?;
    let mut last = None;
    for inner in stmts {
        if let Some(r) = compile_statement(cx, inner)? {
            last = Some(r);
        }
    }
    Ok(last)
}

impl HoistedFunctions<'_, '_> {
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.last.contains_key(name)
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.last.keys().copied()
    }

    /// Allocate every destination first. A closure body may reference a
    /// sibling declared later. Only surviving declarations are compiled,
    /// in order of their last occurrence.
    pub(crate) fn instantiate(self, cx: &mut Compiler) -> Result<(), CompileError> {
        use crate::compiler::VarTarget;
        let mut pending = Vec::with_capacity(self.last.len());
        let top = cx.stack.len() == 1 && cx.scopes.len() == 1;
        for (index, (name, f)) in self.named.into_iter().enumerate() {
            if self.last[name] != index {
                continue;
            }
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
            cx.next_fn_declaration = true;
            let record = compile_function_full(
                cx,
                name,
                &f.params,
                &f.body,
                span,
                f.r#async,
                f.generator,
                false,
            )?;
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
                    let index = cx.intern_string_constant(name);
                    cx.emit(
                        Op::DefineGlobalVar,
                        [Operand::ConstIndex(index), Operand::Register(tmp)],
                        span,
                    );
                }
            } else {
                let index = cx.intern_string_constant(name);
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
        if let Some(f) = self.default {
            let span = (f.span.start, f.span.end);
            let record = compile_function_full(
                cx,
                "default",
                &f.params,
                &f.body,
                span,
                f.r#async,
                f.generator,
                false,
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
    stmts: &[Statement<'_>],
    formals: Option<&[&str]>,
    lexicals: &[(String, bool)],
    span: (u32, u32),
) -> Result<(), CompileError> {
    if cx.is_strict {
        return Ok(());
    }
    let mut blocked: HashSet<String> = lexicals.iter().map(|(name, _)| name.clone()).collect();
    if let Some(names) = formals {
        blocked.extend(names.iter().map(|&name| name.to_owned()));
        blocked.insert("arguments".to_string());
    }
    let (candidates, eligible_spans) =
        crate::annex_b::collect_annex_b_candidates_spanned(stmts, &blocked);
    if candidates.is_empty() {
        return Ok(());
    }
    cx.annex_b_eligible_spans.extend(eligible_spans);
    let global_mirror =
        cx.stack.len() == 1 && cx.module_state.is_none() && !cx.suppress_global_mirror;
    for name in candidates {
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
                let name_idx = cx.intern_string_constant(&name);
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
