//! Declaration collection during the capture walk.
//!
//! # Contents
//! - [Declarations] records instantiation order using the unit's name IDs.
//! - [Scope] checks lexical conflicts and filters Annex B candidates on exit.
//!
//! # Invariants
//! - Each var reaches its variable owner once, even inside a loop or switch.
//!   A lexical scope sees only vars recorded since its own entry.
//! - Direct declarations and statement positions belong to one parser arena.
//!   Node addresses are lookup keys only. No AST reference escapes the walk.
//! - A switch has one lexical scope. Each site retains its clause index.
//!
//! # See also
//! - [crate::hoist] instantiates these lists before lowering their statements.

use super::{BODY_BOUND, Builder, CaptureFacts, FrameKind, NameId};
use crate::HashMap;
use oxc_ast::ast::{
    BindingPattern, Declaration, ExportDefaultDeclarationKind, Function, Statement, SwitchCase,
    VariableDeclaration,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::Span;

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

#[derive(Debug, Default)]
pub(crate) struct Declarations {
    pub vars: Vec<Var>,
    pub lexicals: Vec<Lexical>,
    pub functions: Vec<FunctionSite>,
    pub annex: Vec<(NameId, u32)>,
    pub catch: Vec<NameId>,
}

#[derive(Debug)]
pub(crate) struct Var {
    pub name: NameId,
    pub function: bool,
}

#[derive(Debug)]
pub(crate) struct Lexical {
    pub name: NameId,
    pub constant: bool,
    pub clause: u32,
}

#[derive(Debug)]
pub(crate) struct FunctionSite {
    pub name: Option<NameId>,
    pub statement: u32,
    pub clause: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Body,
    Module,
    Block,
    Switch,
    Loop,
    Catch { simple: bool },
}

impl Kind {
    fn variable(self) -> bool {
        matches!(self, Self::Body | Self::Module)
    }

    fn duplicate(self) -> &'static str {
        match self {
            Self::Module => "MODULE_DUPLICATE_LEXICAL_DECL",
            Self::Switch => "SWITCH_DUPLICATE_LEXICAL_DECL",
            Self::Loop => "FOR_HEAD_DUPLICATE_BINDING",
            _ => "BLOCK_DUPLICATE_LEXICAL_DECL",
        }
    }

    fn conflict(self) -> &'static str {
        match self {
            Self::Module => "MODULE_LEXICAL_VAR_CONFLICT",
            Self::Switch => "SWITCH_LEXICAL_VAR_CLASH",
            Self::Loop => "FOR_HEAD_LEXICAL_VAR_CONFLICT",
            _ => "BLOCK_LEXICAL_VAR_CONFLICT",
        }
    }
}

struct VarSite {
    slot: usize,
    last: u32,
    span: Span,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Binding {
    Import(u32),
    Catch,
    PlainFunction,
    Other,
}

/// Transient state. Only the ordered output survives closing this scope.
pub(super) struct Scope {
    kind: Kind,
    key: usize,
    owner: usize,
    start: u32,
    vars: HashMap<NameId, VarSite>,
    lexical: indexmap::IndexMap<NameId, Binding, rustc_hash::FxBuildHasher>,
    last_function: HashMap<NameId, usize>,
    nested: Vec<(NameId, u32)>,
    output: Declarations,
}

impl Scope {
    pub(super) fn binding(&self, name: NameId) -> Option<Binding> {
        self.lexical
            .get(&name)
            .copied()
            .or_else(|| self.vars.contains_key(&name).then_some(Binding::Other))
    }
}

pub(super) fn key<T>(items: &[T]) -> usize {
    if items.is_empty() {
        0
    } else {
        items.as_ptr() as usize
    }
}

impl CaptureFacts {
    fn declarations_at(&self, key: usize) -> &Declarations {
        static EMPTY: Declarations = Declarations {
            vars: Vec::new(),
            lexicals: Vec::new(),
            functions: Vec::new(),
            annex: Vec::new(),
            catch: Vec::new(),
        };
        self.declarations.get(&key).unwrap_or(&EMPTY)
    }

    pub(crate) fn declarations(&self, stmts: &[Statement<'_>]) -> &Declarations {
        self.declarations_at(key(stmts))
    }

    pub(crate) fn switch_declarations(&self, cases: &[SwitchCase<'_>]) -> &Declarations {
        self.declarations_at(key(cases))
    }

    pub(crate) fn catch_declarations(
        &self,
        handler: &oxc_ast::ast::CatchClause<'_>,
    ) -> &Declarations {
        self.declarations_at(std::ptr::from_ref(handler) as usize)
    }

    pub(crate) fn loop_lexicals(&self, decl: &VariableDeclaration<'_>) -> &[Lexical] {
        &self
            .declarations_at(std::ptr::from_ref(decl) as usize)
            .lexicals
    }
}

/// Only indexed declaration sites are read during emission.
pub(crate) fn function_at<'r, 'a>(mut stmt: &'r Statement<'a>) -> Option<&'r Function<'a>> {
    while let Statement::LabeledStatement(label) = stmt {
        stmt = &label.body;
    }
    match stmt {
        Statement::FunctionDeclaration(f) => Some(f),
        Statement::ExportDeclaration(export) => match &export.declaration {
            Declaration::FunctionDeclaration(f) => Some(f),
            _ => None,
        },
        Statement::ExportDefaultDeclaration(export) => match &export.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => Some(f),
            _ => None,
        },
        _ => None,
    }
}

impl<'a> Builder<'_, 'a> {
    fn current(&mut self) -> &mut Scope {
        self.declarations
            .last_mut()
            .expect("open declaration scope")
    }

    pub(super) fn open(&mut self, key: usize, kind: Kind) {
        let owner = if kind.variable() {
            self.declarations.len()
        } else {
            self.current().owner
        };
        self.declarations.push(Scope {
            key,
            kind,
            owner,
            start: self.var_serial,
            vars: HashMap::default(),
            lexical: Default::default(),
            last_function: HashMap::default(),
            nested: Vec::new(),
            output: Declarations::default(),
        });
    }

    pub(super) fn close(&mut self) {
        let mut scope = self.declarations.pop().expect("balanced declarations");
        if scope.kind == Kind::Module {
            self.module.as_mut().expect("module items").finish_exports(
                &self.facts,
                &scope,
                self.early.as_mut().expect("checked module"),
            );
        }
        let vars = if scope.kind.variable() {
            &scope.vars
        } else {
            &self.declarations[scope.owner].vars
        };
        let blocks_var = |binding: &Binding| {
            *binding != Binding::Catch || scope.kind != Kind::Catch { simple: true }
        };
        if let Some(early) = &mut self.early {
            // Source order is stable even for a switch spanning many clauses.
            for (&name, binding) in &scope.lexical {
                if blocks_var(binding)
                    && let Some(site) = vars.get(&name)
                    && site.last > scope.start
                {
                    early.declaration_error(
                        scope.kind.conflict(),
                        self.facts.name(name),
                        "conflicts with a var declaration",
                        Some(site.span),
                    );
                }
            }
        }
        let output = &mut scope.output;
        // An enclosing block's function blocks only deeper sites. Its own
        // declaration can still extend the enclosing variable environment.
        let nested = scope
            .nested
            .into_iter()
            .filter(|(name, _)| !scope.lexical.get(name).is_some_and(blocks_var));
        if scope.kind.variable() {
            let frame = self.top();
            output.annex.extend(nested.filter(|&(name, _)| {
                frame.kind == FrameKind::Unit
                    || (name != super::ARGUMENTS && !frame.facts.formals.contains(name))
            }));
        } else {
            let parent = &mut self.current().nested;
            parent.extend(std::mem::take(&mut output.annex));
            parent.extend(nested);
        }
        let mut index = 0;
        output.functions.retain(|site| {
            let keep = site.name.is_none_or(|id| scope.last_function[&id] == index);
            index += 1;
            keep
        });
        if !output.vars.is_empty()
            || !output.lexicals.is_empty()
            || !output.functions.is_empty()
            || !output.annex.is_empty()
            || !output.catch.is_empty()
        {
            let previous = self.facts.declarations.insert(scope.key, scope.output);
            debug_assert!(previous.is_none());
        }
    }

    pub(super) fn record_var(&mut self, name: NameId, span: Span, function: bool) {
        let owner = self.current().owner;
        let root = &mut self.declarations[owner];
        self.var_serial += 1;
        let site = root.vars.entry(name).or_insert_with(|| {
            let slot = root.output.vars.len();
            root.output.vars.push(Var { name, function });
            VarSite {
                slot,
                last: 0,
                span,
            }
        });
        site.last = self.var_serial;
        site.span = span;
        root.output.vars[site.slot].function |= function;
    }

    fn bind(&mut self, name: NameId, binding: Binding, span: Option<Span>) {
        let scope = self.current();
        let kind = scope.kind;
        let Some(previous) = scope.lexical.insert(name, binding) else {
            return;
        };
        let Some(early) = &mut self.early else { return };
        if previous == Binding::Catch {
            early.declaration_error(
                "CATCH_PARAM_LEXICAL_CONFLICT",
                self.facts.name(name),
                "conflicts with the catch parameter",
                span,
            );
        } else if early.is_strict() || binding != Binding::PlainFunction || previous != binding {
            early.declaration_error(
                kind.duplicate(),
                self.facts.name(name),
                "is already declared in this scope",
                span,
            );
        }
    }

    pub(super) fn catch_binding(&mut self, name: NameId, span: Span) {
        self.bind(name, Binding::Catch, Some(span));
        self.current().output.catch.push(name);
    }

    pub(super) fn import(&mut self, local: &str, span: Span, index: u32) {
        let id = self.facts.intern(local);
        self.bind(id, Binding::Import(index), Some(span));
    }

    pub(super) fn lexical(&mut self, name: NameId, span: Span, constant: bool, clause: u32) {
        self.bind(name, Binding::Other, Some(span));
        if self.current().kind == Kind::Body {
            let frame = self.top();
            let formal = frame.facts.formals.contains(name);
            let arrow = frame.kind == FrameKind::Arrow;
            if frame.kind != FrameKind::Unit {
                frame.mark(name, BODY_BOUND);
            }
            if formal && let Some(early) = &mut self.early {
                early.declaration_error(
                    if arrow {
                        "ARROW_PARAM_LEXICAL_REDECLARATION"
                    } else {
                        "FUNCTION_PARAM_LEXICAL_REDECLARATION"
                    },
                    self.facts.name(name),
                    "conflicts with a parameter",
                    Some(span),
                );
            }
        }
        self.current().output.lexicals.push(Lexical {
            name,
            constant,
            clause,
        });
    }

    fn function_site(&mut self, f: &Function<'a>, statement: u32, clause: u32) {
        if f.declare || f.body.is_none() {
            return;
        }
        let name = f.id.as_ref().map(|id| self.facts.intern_ident(id.name));
        if let Some(name) = name {
            let kind = self.current().kind;
            if kind == Kind::Body {
                self.record_var(name, f.span, true);
                self.top().mark(name, BODY_BOUND);
            } else {
                let plain = !f.r#async && !f.generator;
                self.bind(
                    name,
                    if plain {
                        Binding::PlainFunction
                    } else {
                        Binding::Other
                    },
                    Some(f.span),
                );
                if plain
                    && kind != Kind::Module
                    && !self.early.as_ref().is_some_and(|e| e.is_strict())
                {
                    self.current().output.annex.push((name, f.span.start));
                }
            }
            let scope = self.current();
            scope
                .last_function
                .insert(name, scope.output.functions.len());
        }
        self.current().output.functions.push(FunctionSite {
            name,
            statement,
            clause,
        });
    }

    pub(super) fn walk_list(&mut self, stmts: &[Statement<'a>], clause: u32) {
        let root = self.current().kind == Kind::Module;
        for (index, stmt) in stmts.iter().enumerate() {
            if root {
                self.module_item(stmt);
                if matches!(stmt, Statement::ImportDeclaration(_)) {
                    continue;
                }
            }
            let exported = root && matches!(stmt, Statement::ExportDeclaration(_));
            let class = match stmt {
                Statement::VariableDeclaration(_) => {
                    self.lexical_clause = Some((clause, exported));
                    None
                }
                Statement::ClassDeclaration(c) => c.id.as_ref(),
                Statement::ExportDeclaration(export) => match &export.declaration {
                    Declaration::VariableDeclaration(_) => {
                        self.lexical_clause = Some((clause, exported));
                        None
                    }
                    Declaration::ClassDeclaration(c) => c.id.as_ref(),
                    _ => None,
                },
                Statement::ExportDefaultDeclaration(export) => match &export.declaration {
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => c.id.as_ref(),
                    _ => None,
                },
                _ => None,
            };
            if let Some(id) = class {
                let name = self.facts.intern_ident(id.name);
                if exported && let Some(items) = &mut self.module {
                    items.export_local(&id.name);
                }
                self.lexical(name, id.span, false, clause);
            } else if let Some(f) = function_at(stmt) {
                if exported
                    && let Some(id) = &f.id
                    && let Some(items) = &mut self.module
                {
                    items.export_local(&id.name);
                }
                self.function_site(f, index as u32, clause);
            }
            if root {
                walk::walk_statement(self, stmt);
            } else {
                self.visit_statement(stmt);
            }
            self.lexical_clause = None;
        }
    }

    pub(super) fn list(&mut self, stmts: &[Statement<'a>], kind: Kind) {
        self.open(key(stmts), kind);
        self.walk_list(stmts, 0);
        self.close();
    }

    pub(super) fn head(&mut self, decl: &VariableDeclaration<'a>, iteration: bool) -> bool {
        self.iteration_write = iteration;
        if decl.kind.is_var() {
            return false;
        }
        self.open(std::ptr::from_ref(decl) as usize, Kind::Loop);
        self.lexical_clause = Some((0, false));
        true
    }
}
