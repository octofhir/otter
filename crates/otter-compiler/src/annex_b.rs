//! Annex B.3.3 block-level function declaration web-compat semantics.
//!
//! In sloppy mode, a `function f() {}` declared inside a block also
//! creates an initialized (`undefined`) `var`-style binding `f` in
//! the enclosing function / script / eval variable scope — unless
//! replacing the declaration with `var f` would produce an early
//! error (a lexical `f` anywhere between the block and the variable
//! scope, or a parameter named `f`). When the declaration's source
//! position is evaluated, the var binding is updated with the block
//! binding's current value.
//!
//! # Contents
//! - [`collect_annex_b_candidates`] — static walk producing the
//!   candidate name list for one function / script / eval body.
//!
//! # Invariants
//! - The walk never crosses into nested function bodies — their
//!   block-level declarations extend *their own* variable scope.
//! - A name blocked at any depth on the path stays blocked for all
//!   deeper blocks (the `blocked` set only grows downward).
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-block-level-function-declarations-web-legacy-compatibility-semantics>

use crate::HashSet;

use oxc_ast::ast::Statement;

use crate::hoist::for_each_bound_identifier;

/// Collect Annex B.3.3 var-extension candidates from a function /
/// script / eval body, with the source span starts of every *eligible*
/// declaration site. `blocked` carries the names that can never
/// receive the extension: top-level lexical names, parameter names,
/// and (when the arguments object is materialised) `"arguments"`. A later
/// same-name declaration whose own path is blocked (a `let` in an
/// enclosing block, for example) shares the candidate name but must
/// not sync the var-scope binding at its source position.
pub(crate) fn collect_annex_b_candidates_spanned(
    stmts: &[Statement<'_>],
    blocked: &HashSet<String>,
) -> (Vec<String>, HashSet<u32>) {
    let mut out = Vec::new();
    let mut seen = HashSet::default();
    let mut spans = HashSet::default();
    for stmt in stmts {
        walk_statement(stmt, blocked, &mut out, &mut seen, &mut spans);
    }
    (out, spans)
}

/// Record `f` as a candidate unless its name is blocked.
fn record_function(
    f: &oxc_ast::ast::Function<'_>,
    blocked: &HashSet<String>,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    spans: &mut HashSet<u32>,
) {
    // §B.3.3 applies to plain functions only — generator / async /
    // async-generator block declarations never receive the extension.
    if f.declare || f.r#async || f.generator {
        return;
    }
    if let Some(id) = &f.id {
        let name = id.name.as_str();
        if !blocked.contains(name) {
            spans.insert(f.span.start);
            if seen.insert(name.to_string()) {
                out.push(name.to_string());
            }
        }
    }
}

/// Walk one statement-list scope: candidates are the block's direct
/// function declarations (minus the block's own `let`/`const`/`class`
/// blockers); deeper blocks additionally treat this block's function
/// names as lexical blockers.
fn walk_block<'r, 'a: 'r>(
    stmts: impl Iterator<Item = &'r Statement<'a>> + Clone,
    blocked: &HashSet<String>,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    spans: &mut HashSet<u32>,
) {
    let mut blocked = blocked.clone();
    let mut functions = Vec::new();
    for stmt in stmts.clone() {
        match stmt {
            Statement::VariableDeclaration(d)
                if matches!(
                    d.kind,
                    oxc_ast::ast::VariableDeclarationKind::Let
                        | oxc_ast::ast::VariableDeclarationKind::Const
                ) =>
            {
                extend_with_declaration_names(d, &mut blocked)
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    blocked.insert(id.name.to_string());
                }
            }
            Statement::FunctionDeclaration(f) => functions.push(f),
            _ => {}
        }
    }
    for function in &functions {
        record_function(function, &blocked, out, seen, spans);
    }
    blocked.extend(
        functions
            .into_iter()
            .filter_map(|f| f.id.as_ref().map(|id| id.name.to_string())),
    );
    for stmt in stmts {
        walk_statement(stmt, &blocked, out, seen, spans);
    }
}

fn walk_statement(
    stmt: &Statement<'_>,
    blocked: &HashSet<String>,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    spans: &mut HashSet<u32>,
) {
    match stmt {
        Statement::BlockStatement(b) => walk_block(b.body.iter(), blocked, out, seen, spans),
        Statement::IfStatement(s) => {
            // §B.3.2 FunctionDeclarations in IfStatement clauses act
            // like single-statement blocks.
            walk_branch_statement(&s.consequent, blocked, out, seen, spans);
            if let Some(alt) = &s.alternate {
                walk_branch_statement(alt, blocked, out, seen, spans);
            }
        }
        Statement::ForStatement(s) => {
            let mut body_blocked = blocked.clone();
            if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(d)) = &s.init
                && matches!(
                    d.kind,
                    oxc_ast::ast::VariableDeclarationKind::Let
                        | oxc_ast::ast::VariableDeclarationKind::Const
                )
            {
                extend_with_declaration_names(d, &mut body_blocked);
            }
            walk_branch_statement(&s.body, &body_blocked, out, seen, spans);
        }
        Statement::ForInStatement(s) => {
            let mut body_blocked = blocked.clone();
            extend_with_for_head_names(&s.left, &mut body_blocked);
            walk_branch_statement(&s.body, &body_blocked, out, seen, spans);
        }
        Statement::ForOfStatement(s) => {
            let mut body_blocked = blocked.clone();
            extend_with_for_head_names(&s.left, &mut body_blocked);
            walk_branch_statement(&s.body, &body_blocked, out, seen, spans);
        }
        Statement::WhileStatement(s) => walk_branch_statement(&s.body, blocked, out, seen, spans),
        Statement::DoWhileStatement(s) => walk_branch_statement(&s.body, blocked, out, seen, spans),
        Statement::WithStatement(s) => walk_branch_statement(&s.body, blocked, out, seen, spans),
        Statement::LabeledStatement(s) => {
            // A labelled function declaration is itself a candidate
            // (legacy LabelledFunction production).
            walk_branch_statement(&s.body, blocked, out, seen, spans);
        }
        Statement::TryStatement(s) => {
            walk_block(s.block.body.iter(), blocked, out, seen, spans);
            if let Some(handler) = &s.handler {
                // §B.3.5 — a *simple* catch parameter does not block
                // the extension (VariableStatements in Catch Blocks);
                // destructuring catch parameters keep the early error.
                let mut catch_blocked = blocked.clone();
                if let Some(param) = &handler.param
                    && !matches!(
                        param.pattern,
                        oxc_ast::ast::BindingPattern::BindingIdentifier(_)
                    )
                {
                    for_each_bound_identifier(&param.pattern, &mut |name, _| {
                        catch_blocked.insert(name.to_owned());
                    });
                }
                walk_block(handler.body.body.iter(), &catch_blocked, out, seen, spans);
            }
            if let Some(finalizer) = &s.finalizer {
                walk_block(finalizer.body.iter(), blocked, out, seen, spans);
            }
        }
        Statement::SwitchStatement(s) => {
            // The whole CaseBlock is one lexical scope.
            walk_block(
                s.cases.iter().flat_map(|case| case.consequent.iter()),
                blocked,
                out,
                seen,
                spans,
            );
        }
        _ => {}
    }
}

/// A single-statement branch body (if/loop/label arms): a direct
/// `FunctionDeclaration` is a candidate; anything else recurses.
fn walk_branch_statement(
    stmt: &Statement<'_>,
    blocked: &HashSet<String>,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    spans: &mut HashSet<u32>,
) {
    if let Statement::FunctionDeclaration(f) = stmt {
        record_function(f, blocked, out, seen, spans);
        return;
    }
    walk_statement(stmt, blocked, out, seen, spans);
}

/// Push every leaf name a lexical `VariableDeclaration` declares.
fn extend_with_declaration_names(
    d: &oxc_ast::ast::VariableDeclaration<'_>,
    blocked: &mut HashSet<String>,
) {
    for declarator in &d.declarations {
        for_each_bound_identifier(&declarator.id, &mut |name, _| {
            blocked.insert(name.to_owned());
        });
    }
}

/// §14.7.5 — a `let` / `const` for-in/of head declares per-iteration
/// lexical bindings that block the extension inside the body.
fn extend_with_for_head_names(
    left: &oxc_ast::ast::ForStatementLeft<'_>,
    blocked: &mut HashSet<String>,
) {
    if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(d) = left
        && matches!(
            d.kind,
            oxc_ast::ast::VariableDeclarationKind::Let
                | oxc_ast::ast::VariableDeclarationKind::Const
        )
    {
        extend_with_declaration_names(d, blocked);
    }
}
