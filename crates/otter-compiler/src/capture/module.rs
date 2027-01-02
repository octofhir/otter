//! ES module records gathered by the unit's capture walk.
//!
//! # Contents
//! - [analyze_module] binds a lowering operation to the original parser arena.
//! - [ModuleItems] resolves local export aliases at module-scope exit.
//! - [prefetch_module_requests] scans for edges alone on remote discovery.
//!
//! # Invariants
//! - Static requests precede dynamic requests. Only static indices occur
//!   in bindings and re-exports. A type-only import creates no runtime name.
//! - Only the graph resolves host requests. Syntax errors in the body
//!   still allow a web loader to discover the static dependency list.
//! - Only the compiled fragment and owned requests outlive the parser.
//!
//! # See also
//! - [crate::ModuleAnalysis::compile] consumes the analyzed unit.
//! - [crate::compiled_module] owns the fragment and export format.

mod emit;

use super::{Builder, CaptureFacts};
use crate::{CompileError, CompiledExport, module_export_name_to_str, strict_validation};
use indexmap::IndexSet;
use otter_bytecode::{ImportBinding, ModuleRequestKind, ModuleResolution};
use oxc_ast::ast::{Expression, Program, Statement};
use oxc_ast_visit::{Visit, walk};
use std::sync::Arc;

/// A pending compilation scoped to one immutable parse. The host can
/// discover dependencies but cannot replace the compiler’s request indices.
pub struct ModuleAnalysis<'p, 'a> {
    /// Static requests in source order, then literal dynamic requests.
    requests: Vec<ModuleResolution>,
    program: &'p Program<'a>,
    capture: Result<CaptureFacts, CompileError>,
    exports: Vec<CompiledExport>,
    exported_names: crate::HashSet<String>,
    stars: Vec<u32>,
    bindings: Vec<ImportBinding>,
}

impl ModuleAnalysis<'_, '_> {
    /// Dependencies in source order before any host resolution.
    #[must_use]
    pub fn requests(&self) -> &[ModuleResolution] {
        &self.requests
    }
}

/// Collect requests, bindings and capture facts in the same traversal.
///
/// # Errors
/// Rejects invalid module items, specifiers or import attributes.
pub fn analyze_module<'p, 'a>(
    program: &'p Program<'a>,
) -> Result<ModuleAnalysis<'p, 'a>, otter_syntax::SyntaxError> {
    let mut items = ModuleItems::default();
    let (facts, mut early) = CaptureFacts::of_checked_unit(
        &program.body,
        None,
        Some(&mut items),
        strict_validation::EarlyErrors::new(
            &program.directives,
            strict_validation::EarlyErrorContext {
                source_strict: true,
                new_target_restriction: Some(otter_syntax::SourceGoal::Module),
                private_names: Some(crate::HashSet::default()),
                ..Default::default()
            },
        ),
    );
    items
        .bindings
        .sort_unstable_by(|a, b| a.local.cmp(&b.local));
    Ok(ModuleAnalysis {
        program,
        capture: early
            .strict_result()
            .and_then(|()| early.block_result())
            .map(|()| facts),
        requests: items.edges.finish()?,
        exports: items.exports,
        exported_names: items.exported_names,
        stars: items.stars,
        bindings: items.bindings,
    })
}

/// Best-effort remote discovery has no lowering phase or live parser
/// arena to retain. Use the compiler's edge rules without building scopes.
///
/// # Errors
/// Rejects invalid module names, items, specifiers or import attributes.
pub fn prefetch_module_requests(
    program: &Program<'_>,
) -> Result<Vec<ModuleResolution>, otter_syntax::SyntaxError> {
    let mut edges = Edges::default();
    for stmt in &program.body {
        edges.static_request(stmt);
        if edges.error.is_some() {
            break;
        }
        walk::walk_statement(&mut edges, stmt);
    }
    edges.finish()
}

#[derive(Default)]
pub(super) struct Edges {
    error: Option<otter_syntax::SyntaxError>,
    diagnostics: Vec<otter_syntax::SyntaxDiagnostic>,
    requests: IndexSet<ModuleResolution>,
    dynamic: IndexSet<ModuleResolution>,
}

impl Edges {
    fn finish(self) -> Result<Vec<ModuleResolution>, otter_syntax::SyntaxError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        if !self.diagnostics.is_empty() {
            return Err(otter_syntax::SyntaxError {
                messages: self.diagnostics.iter().map(|d| d.message.clone()).collect(),
                diagnostics: self.diagnostics,
            });
        }

        Ok(self.requests.into_iter().chain(self.dynamic).collect())
    }

    fn static_request(&mut self, stmt: &Statement<'_>) -> Option<u32> {
        match stmt {
            Statement::ImportDeclaration(decl) if !decl.import_kind.is_type() => {
                let is_deferred = matches!(decl.phase, Some(oxc_ast::ast::ImportPhase::Defer));
                if is_deferred
                    && !matches!(
                        decl.specifiers.as_ref().map(|s| s.as_slice()),
                        Some([
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(_)
                        ])
                    )
                {
                    self.error = Some(otter_syntax::SyntaxError::from_messages(vec![
                        "SyntaxError: `import defer` may only be used with a namespace import"
                            .into(),
                    ]));
                    return None;
                }
                let kind = if is_deferred {
                    ModuleRequestKind::Deferred
                } else {
                    ModuleRequestKind::Eager
                };

                self.record_request(&decl.source, decl.with_clause.as_deref(), kind)
            }
            Statement::ExportFromDeclaration(decl) if !decl.export_kind.is_type() => self
                .record_request(
                    &decl.source,
                    decl.with_clause.as_deref(),
                    ModuleRequestKind::Eager,
                ),
            Statement::ExportAllDeclaration(decl) if !decl.export_kind.is_type() => self
                .record_request(
                    &decl.source,
                    decl.with_clause.as_deref(),
                    ModuleRequestKind::Eager,
                ),
            _ => None,
        }
    }

    fn record_request(
        &mut self,
        source: &oxc_ast::ast::StringLiteral<'_>,
        attributes: Option<&oxc_ast::ast::WithClause<'_>>,
        kind: ModuleRequestKind,
    ) -> Option<u32> {
        let request = otter_syntax::module_literal_text(source).and_then(|specifier| {
            Ok(ModuleResolution {
                specifier: Arc::from(specifier),
                attr_type: otter_syntax::module_attribute_type(attributes)?,
                kind,
                target: None,
            })
        });
        match request {
            Ok(edge) => Some(self.requests.insert_full(edge).0 as u32),
            Err(error) => {
                self.error = Some(error);
                None
            }
        }
    }

    /// §16.2.1.2 applies inside nested non-async functions as well.
    fn check_module_name(&mut self, name: &str, span: oxc_span::Span) {
        if name != "await" {
            return;
        }
        self.diagnostics.push(otter_syntax::SyntaxDiagnostic {
            code: "MODULE_AWAIT_IDENTIFIER".to_string(),
            message: "SyntaxError: `await` is a reserved word in module code (§16.2.1.2)"
                .to_string(),
            range: Some((span.start, span.end)),
            help: Some("rename the binding — module code cannot use `await` as a name".to_string()),
        });
    }

    pub(super) fn nested_statement(&mut self, stmt: &Statement<'_>) {
        if self.error.is_some() {
            return;
        }
        let kind = match stmt {
            Statement::ImportDeclaration(_) => "import",
            Statement::ExportDeclaration(_)
            | Statement::ExportNamedDeclaration(_)
            | Statement::ExportFromDeclaration(_)
            | Statement::ExportDefaultDeclaration(_)
            | Statement::ExportAllDeclaration(_) => "export",
            _ => return,
        };
        self.error = Some(otter_syntax::SyntaxError::from_messages(vec![format!(
            "SyntaxError: `{kind}` declarations may only appear at the top level of a module"
        )]));
    }

    pub(super) fn dynamic_import(&mut self, imp: &oxc_ast::ast::ImportExpression<'_>) {
        if let Expression::StringLiteral(lit) = &imp.source
            && let Some(text) = lit.value.as_str()
        {
            self.dynamic.insert(ModuleResolution {
                specifier: Arc::from(text),
                attr_type: None,
                kind: ModuleRequestKind::Dynamic,
                target: None,
            });
        }
    }
}

// Only remote discovery drives this visitor. The compiler feeds the same
// edge collector directly from its declaration and expression hooks.
impl<'a> Visit<'a> for Edges {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        self.nested_statement(stmt);
        if self.error.is_none() {
            walk::walk_statement(self, stmt);
        }
    }

    fn visit_import_declaration(&mut self, decl: &oxc_ast::ast::ImportDeclaration<'a>) {
        if !decl.import_kind.is_type() {
            walk::walk_import_declaration(self, decl);
        }
    }

    fn visit_label_identifier(&mut self, it: &oxc_ast::ast::LabelIdentifier<'a>) {
        self.check_module_name(&it.name, it.span);
    }

    fn visit_binding_identifier(&mut self, it: &oxc_ast::ast::BindingIdentifier<'a>) {
        self.check_module_name(&it.name, it.span);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        self.check_module_name(&it.name, it.span);
    }

    fn visit_import_expression(&mut self, it: &oxc_ast::ast::ImportExpression<'a>) {
        self.dynamic_import(it);
        walk::walk_import_expression(self, it);
    }
}

#[derive(Default)]
pub(crate) struct ModuleItems {
    pub(super) edges: Edges,
    exports: Vec<CompiledExport>,
    bindings: Vec<ImportBinding>,
    exported_names: crate::HashSet<String>,
    stars: Vec<u32>,
}

impl ModuleItems {
    pub(super) fn export_local(&mut self, name: &str) {
        self.exports.push(CompiledExport::Local {
            name: name.to_owned(),
            local: name.to_owned(),
        });
    }

    fn export_named_declaration(&mut self, decl: &oxc_ast::ast::ExportNamedDeclaration<'_>) {
        if decl.export_kind.is_type() {
            return;
        }
        for spec in &decl.specifiers {
            if spec.export_kind.is_type() {
                continue;
            }
            self.exports.push(CompiledExport::Local {
                name: module_export_name_to_str(&spec.exported),
                local: module_export_name_to_str(&spec.local),
            });
        }
    }

    /// Local export lists may precede their imports. Resolve them while
    /// the root declaration table still exists, before sorting bindings.
    pub(super) fn finish_exports(
        &mut self,
        facts: &CaptureFacts,
        scope: &super::declarations::Scope,
        early: &mut strict_validation::EarlyErrors,
    ) {
        use super::declarations::Binding;
        for export in &mut self.exports {
            let CompiledExport::Local { name, local } = export else {
                continue;
            };
            if local == "default" {
                continue;
            }
            let binding = facts.id_of(local).and_then(|id| scope.binding(id));
            match binding {
                Some(Binding::Import(index)) => {
                    let import = &self.bindings[index as usize];
                    let name = std::mem::take(name);
                    let request = import.request;
                    *export = match &import.name {
                        Some(imported) => CompiledExport::Forward {
                            name,
                            request,
                            imported: imported.clone(),
                        },
                        None => CompiledExport::Namespace { name, request },
                    };
                }
                Some(_) => {
                    self.exported_names.insert(local.clone());
                }
                None => early.declaration_error(
                    "MODULE_UNDECLARED_EXPORT",
                    local,
                    "is exported but has no declaration",
                    None,
                ),
            }
        }
    }

    fn export_default_declaration(&mut self, decl: &oxc_ast::ast::ExportDefaultDeclaration<'_>) {
        let local = match &decl.declaration {
            oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                function.id.as_ref().map(|id| id.name.as_str().to_string())
            }
            oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                class.id.as_ref().map(|id| id.name.as_str().to_string())
            }
            _ => None,
        };
        self.exports.push(CompiledExport::Local {
            name: "default".into(),
            local: local.unwrap_or_else(|| "default".into()),
        });
    }
}

impl<'a> Builder<'_, 'a> {
    fn bind_imports(&mut self, decl: &oxc_ast::ast::ImportDeclaration<'a>, request: u32) {
        for spec in decl.specifiers.iter().flatten() {
            use oxc_ast::ast::ImportDeclarationSpecifier as Spec;
            let (name, local) = match spec {
                Spec::ImportSpecifier(s) if s.import_kind.is_type() => continue,
                Spec::ImportSpecifier(s) => {
                    (Some(module_export_name_to_str(&s.imported)), &s.local)
                }
                Spec::ImportDefaultSpecifier(s) => (Some("default".to_string()), &s.local),
                Spec::ImportNamespaceSpecifier(s) => (None, &s.local),
            };
            self.visit_binding_identifier(local);
            let bindings = &mut self.module.as_mut().expect("module import").bindings;
            let index = bindings.len() as u32;
            bindings.push(ImportBinding {
                request,
                local: local.name.to_string(),
                name,
            });
            self.import(&local.name, local.span, index);
        }
    }

    pub(super) fn module_item(&mut self, stmt: &Statement<'a>) {
        let items = self.module.as_mut().expect("module items at root");
        if items.edges.error.is_some() {
            return;
        }
        match (stmt, items.edges.static_request(stmt)) {
            (Statement::ImportDeclaration(decl), Some(index)) => self.bind_imports(decl, index),
            (Statement::ExportNamedDeclaration(decl), _) => items.export_named_declaration(decl),
            (Statement::ExportDefaultDeclaration(decl), _) => {
                items.export_default_declaration(decl)
            }
            (Statement::ExportFromDeclaration(decl), Some(request)) => {
                for spec in &decl.specifiers {
                    if spec.export_kind.is_type() {
                        continue;
                    }
                    items.exports.push(CompiledExport::Forward {
                        name: module_export_name_to_str(&spec.exported),
                        request,
                        imported: module_export_name_to_str(&spec.local),
                    });
                }
            }
            (Statement::ExportAllDeclaration(decl), Some(request)) => {
                items.exports.push(if let Some(name) = &decl.exported {
                    CompiledExport::Namespace {
                        name: module_export_name_to_str(name),
                        request,
                    }
                } else {
                    items.stars.push(request);
                    CompiledExport::Star { request }
                });
            }
            _ => {}
        }
    }
}
