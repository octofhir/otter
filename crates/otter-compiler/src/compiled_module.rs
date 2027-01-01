//! Compiler-owned runtime boundary metadata.
//!
//! `BytecodeModule` remains the VM execution payload. This module owns the
//! source map and export declarations used by the runtime. The request
//! table moves into bytecode together with the local import bindings.
//!
//! # Contents
//! - [`CompiledModule`] wraps VM bytecode with [`CompiledModuleMetadata`].
//! - Source maps share immutable bytecode tables indexed by local function id.
//! - [`ModuleAnalysis`] numbers requests and ties exports and local aliases to them.
//! - [`analyze_module`] extracts metadata without string parsing.
//!
//! # Invariants
//! - Metadata is derived from the same OXC AST and bytecode the compiler
//!   emits; no regex or source-string parsing is used.
//! - Span ranges point into the original source text offsets.
//! - Build the bounded map before graph relocation, preserving empty slots.
//!   Bytecode owns function names and the source URL is stored once per map.
//! - The linker owns live export resolution. The compiler preserves source names.
//!
//! # See also
//! - [`crate::compile_module_program`]
//! - [`otter_bytecode::ModuleRequests`] owns the final edges and bindings.

use indexmap::IndexSet;
use otter_bytecode::{ImportBinding, ModuleRequestKind, ModuleResolution};
use std::sync::Arc;

use otter_bytecode::{BytecodeModule, SourceKind as BytecodeSourceKind, SpanTable};
use oxc_ast::ast::{Expression, Program, Statement};
use oxc_ast_visit::Visit;
use serde::{Deserialize, Serialize};

use crate::{CompileError, module_export_name_to_str};

/// Hard upper bound for the compiler-owned source-map DTO.
///
/// This is deliberately below the decoded bytecode admission ceiling. The
/// budget includes the encoded span storage retained by the metadata and its
/// slot array and URL, even when bytecode and source maps share the bytes.
pub const MAX_COMPILED_METADATA_BYTES: usize = 64 * 1024 * 1024;

/// Frozen compiler/runtime boundary product for one source module.
///
/// The VM still executes [`BytecodeModule`]. Runtime-facing callers use this
/// wrapper so source spans and module import/export metadata travel with the
/// compiled bytecode instead of being rediscovered later.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledModule {
    /// VM bytecode payload.
    pub bytecode: BytecodeModule,
    /// Source-level metadata owned by the compiler output.
    pub metadata: CompiledModuleMetadata,
}

impl CompiledModule {
    /// Build a compiled module from bytecode and compiler metadata.
    #[must_use]
    pub const fn new(bytecode: BytecodeModule, metadata: CompiledModuleMetadata) -> Self {
        Self { bytecode, metadata }
    }

    /// Build a compiled module whose metadata is derived from bytecode spans.
    ///
    /// # Errors
    /// Returns [`CompileError::MetadataLimit`] when the compact source-map DTO
    /// exceeds its hard budget, or [`CompileError::MetadataAllocation`] when a
    /// bounded reservation fails.
    pub fn from_bytecode(bytecode: BytecodeModule) -> Result<Self, CompileError> {
        let metadata = CompiledModuleMetadata::span_only_from_bytecode(&bytecode)?;
        Ok(Self { bytecode, metadata })
    }

    /// Split into the VM bytecode payload.
    #[must_use]
    pub fn into_bytecode(self) -> BytecodeModule {
        self.bytecode
    }
}

/// Metadata emitted alongside compiled bytecode.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompiledModuleMetadata {
    /// Canonical source URL or caller-supplied module specifier.
    pub source_url: String,
    /// JavaScript or TypeScript source family used for bytecode emission.
    pub source_kind: BytecodeSourceKind,
    /// Local function id indexes this source's tables, including empty slots.
    /// The runtime can retain the entire map after linking moves the functions.
    pub function_spans: Arc<Vec<SpanTable>>,
    /// Export declarations. Forwarding entries index this source's request group.
    pub exports: Vec<CompiledExport>,
}

impl Default for CompiledModuleMetadata {
    fn default() -> Self {
        Self {
            source_url: String::new(),
            source_kind: BytecodeSourceKind::JavaScript,
            function_spans: Arc::default(),
            exports: Vec::new(),
        }
    }
}

impl CompiledModuleMetadata {
    /// Reconstruct diagnostics-only metadata from an immutable bytecode
    /// module.
    ///
    /// This is the cache-hit boundary for classic scripts: source spans,
    /// function names, and module URLs are fully represented in bytecode, so
    /// they can be restored without reparsing source. Import bindings live
    /// in the bytecode. Module cache entries supply exports separately.
    ///
    /// # Errors
    /// Returns [`CompileError::MetadataLimit`] when the compact source-map DTO
    /// exceeds its hard budget, or [`CompileError::MetadataAllocation`] when a
    /// bounded reservation fails.
    pub fn span_only_from_bytecode(bytecode: &BytecodeModule) -> Result<Self, CompileError> {
        Self::span_only_from_bytecode_with_budget(bytecode, MAX_COMPILED_METADATA_BYTES)
    }

    /// Reconstruct diagnostics metadata under a caller-selected stricter
    /// budget.
    ///
    /// `budget` is capped at [`MAX_COMPILED_METADATA_BYTES`]; callers can fail
    /// closed earlier but cannot bypass the engine-wide ceiling.
    ///
    /// # Errors
    /// Returns [`CompileError::MetadataLimit`] when materialization exceeds the
    /// effective budget, or [`CompileError::MetadataAllocation`] when a
    /// bounded reservation fails.
    pub fn span_only_from_bytecode_with_budget(
        bytecode: &BytecodeModule,
        budget: usize,
    ) -> Result<Self, CompileError> {
        let limit_bytes = budget.min(MAX_COMPILED_METADATA_BYTES);
        let check = |requested_bytes| {
            if requested_bytes > limit_bytes {
                Err(CompileError::MetadataLimit {
                    requested_bytes,
                    limit_bytes,
                })
            } else {
                Ok(())
            }
        };
        let count = bytecode.functions.len();
        let mut bytes = bytecode
            .module
            .len()
            .saturating_add(count.saturating_mul(size_of::<SpanTable>()));
        check(bytes)?;
        let mut tables = Vec::new();
        tables
            .try_reserve_exact(count)
            .map_err(|_| CompileError::MetadataAllocation {
                requested_bytes: bytes,
            })?;
        for function in &bytecode.functions {
            bytes = bytes.saturating_add(function.spans.as_bytes().len());
            check(bytes)?;
            tables.push(function.spans.clone());
        }
        Ok(Self {
            source_url: try_clone_metadata_string(&bytecode.module, bytes)?,
            source_kind: bytecode.source_kind,
            function_spans: Arc::new(tables),
            exports: Vec::new(),
        })
    }
}

/// Export metadata emitted by the compiler.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompiledExport {
    /// Only plain `export * from` has no name. A quoted "*" is a name.
    pub name: Option<String>,
    /// Local binding name when the export maps to one.
    pub local: Option<String>,
    /// Index of the eager source request for a re-export, absent for locals.
    pub from: Option<u32>,
}

/// Static requests keep lexical order. Literal dynamic requests follow them.
/// Resolve targets in place. Binding and re-export indices must remain stable.
#[derive(Debug)]
pub struct ModuleAnalysis {
    /// The same records move into bytecode after host resolution.
    pub requests: Vec<ModuleResolution>,
    pub(crate) exports: Vec<CompiledExport>,
    pub(crate) bindings: Vec<ImportBinding>,
}

/// Collect module requests and export declarations in one AST walk.
///
/// # Errors
/// Rejects malformed module specifiers or import attributes.
pub fn analyze_module(program: &Program<'_>) -> Result<ModuleAnalysis, otter_syntax::SyntaxError> {
    let mut visitor = ModuleMetadataVisitor::default();
    for stmt in &program.body {
        // Enter top-level module items directly. Only descendants pass
        // through visit_statement, including bodies inside exported functions.
        oxc_ast_visit::walk::walk_statement(&mut visitor, stmt);
        if let Some(error) = visitor.error {
            return Err(error);
        }
    }
    if !visitor.diagnostics.is_empty() {
        return Err(otter_syntax::SyntaxError {
            messages: visitor
                .diagnostics
                .iter()
                .map(|d| d.message.clone())
                .collect(),
            diagnostics: visitor.diagnostics,
        });
    }
    visitor
        .bindings
        .sort_unstable_by(|a, b| a.local.cmp(&b.local));
    Ok(ModuleAnalysis {
        requests: visitor
            .requests
            .into_iter()
            .chain(visitor.dynamic)
            .collect(),
        exports: visitor.exports,
        bindings: visitor.bindings,
    })
}

fn try_clone_metadata_string(
    value: &str,
    materialized_bytes: usize,
) -> Result<String, CompileError> {
    let mut cloned = String::new();
    cloned
        .try_reserve_exact(value.len())
        .map_err(|_| CompileError::MetadataAllocation {
            requested_bytes: materialized_bytes,
        })?;
    cloned.push_str(value);
    Ok(cloned)
}

#[derive(Default)]
struct ModuleMetadataVisitor {
    error: Option<otter_syntax::SyntaxError>,
    diagnostics: Vec<otter_syntax::SyntaxDiagnostic>,
    requests: IndexSet<ModuleResolution>,
    dynamic: IndexSet<ModuleResolution>,
    exports: Vec<CompiledExport>,
    bindings: Vec<ImportBinding>,
}

impl ModuleMetadataVisitor {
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

    fn record_export(&mut self, name: Option<String>, local: Option<String>, from: Option<u32>) {
        self.exports.push(CompiledExport { name, local, from });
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
}

impl<'a> Visit<'a> for ModuleMetadataVisitor {
    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        self.check_module_name(it.name.as_str(), it.span);
    }

    fn visit_binding_identifier(&mut self, it: &oxc_ast::ast::BindingIdentifier<'a>) {
        self.check_module_name(it.name.as_str(), it.span);
    }

    fn visit_label_identifier(&mut self, it: &oxc_ast::ast::LabelIdentifier<'a>) {
        self.check_module_name(it.name.as_str(), it.span);
    }

    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        if self.error.is_some() {
            return;
        }
        // §16.2.1: declarations are ModuleItems, never nested statements.
        let kind = match stmt {
            Statement::ImportDeclaration(_) => "import",
            Statement::ExportDeclaration(_)
            | Statement::ExportNamedDeclaration(_)
            | Statement::ExportFromDeclaration(_)
            | Statement::ExportDefaultDeclaration(_)
            | Statement::ExportAllDeclaration(_) => "export",
            _ => return oxc_ast_visit::walk::walk_statement(self, stmt),
        };
        self.error = Some(otter_syntax::SyntaxError::from_messages(vec![format!(
            "SyntaxError: `{kind}` declarations may only appear at the top level of a module"
        )]));
    }

    fn visit_import_declaration(&mut self, decl: &oxc_ast::ast::ImportDeclaration<'a>) {
        if decl.import_kind.is_type() {
            return;
        }
        let is_deferred = matches!(decl.phase, Some(oxc_ast::ast::ImportPhase::Defer));
        if is_deferred
            && !matches!(
                decl.specifiers.as_ref().map(|s| s.as_slice()),
                Some([oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(_)])
            )
        {
            self.error = Some(otter_syntax::SyntaxError::from_messages(vec![
                "SyntaxError: `import defer` may only be used with a namespace import".into(),
            ]));
            return;
        }
        let kind = if is_deferred {
            ModuleRequestKind::Deferred
        } else {
            ModuleRequestKind::Eager
        };
        let Some(request) = self.record_request(&decl.source, decl.with_clause.as_deref(), kind)
        else {
            return;
        };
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
            let local = local.name.as_str();
            self.bindings.push(ImportBinding {
                request,
                local: local.to_owned(),
                name,
            });
        }
    }

    fn visit_export_declaration(&mut self, decl: &oxc_ast::ast::ExportDeclaration<'a>) {
        record_exports_from_declaration(self, &decl.declaration);
        oxc_ast_visit::walk::walk_export_declaration(self, decl);
    }

    fn visit_export_named_declaration(&mut self, decl: &oxc_ast::ast::ExportNamedDeclaration<'a>) {
        if decl.export_kind.is_type() {
            return;
        }
        for spec in &decl.specifiers {
            let exported = module_export_name_to_str(&spec.exported);
            let local = Some(module_export_name_to_str(&spec.local));
            self.record_export(Some(exported), local, None);
        }
        oxc_ast_visit::walk::walk_export_named_declaration(self, decl);
    }

    fn visit_export_from_declaration(&mut self, decl: &oxc_ast::ast::ExportFromDeclaration<'a>) {
        if decl.export_kind.is_type() {
            return;
        }
        let Some(request) = self.record_request(
            &decl.source,
            decl.with_clause.as_deref(),
            ModuleRequestKind::Eager,
        ) else {
            return;
        };
        for spec in &decl.specifiers {
            let exported = module_export_name_to_str(&spec.exported);
            let local = Some(module_export_name_to_str(&spec.local));
            self.record_export(Some(exported), local, Some(request));
        }
        oxc_ast_visit::walk::walk_export_from_declaration(self, decl);
    }

    fn visit_export_all_declaration(&mut self, decl: &oxc_ast::ast::ExportAllDeclaration<'a>) {
        if decl.export_kind.is_type() {
            return;
        }
        let Some(request) = self.record_request(
            &decl.source,
            decl.with_clause.as_deref(),
            ModuleRequestKind::Eager,
        ) else {
            return;
        };
        let exported = decl.exported.as_ref().map(module_export_name_to_str);
        self.record_export(exported, None, Some(request));
    }

    fn visit_export_default_declaration(
        &mut self,
        decl: &oxc_ast::ast::ExportDefaultDeclaration<'a>,
    ) {
        let local = match &decl.declaration {
            oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                function.id.as_ref().map(|id| id.name.as_str().to_string())
            }
            oxc_ast::ast::ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                class.id.as_ref().map(|id| id.name.as_str().to_string())
            }
            _ => None,
        };
        self.record_export(Some("default".to_string()), local, None);
        oxc_ast_visit::walk::walk_export_default_declaration(self, decl);
    }

    fn visit_import_expression(&mut self, imp: &oxc_ast::ast::ImportExpression<'a>) {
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
        oxc_ast_visit::walk::walk_import_expression(self, imp);
    }
}

fn record_exports_from_declaration(
    visitor: &mut ModuleMetadataVisitor,
    decl: &oxc_ast::ast::Declaration<'_>,
) {
    match decl {
        oxc_ast::ast::Declaration::VariableDeclaration(var_decl) => {
            // §16.2.3.2 ExportedBindings — BoundNames of each
            // declarator, walking destructuring patterns so
            // `export const { check } = …` records `check`.
            for declarator in &var_decl.declarations {
                let mut names = Vec::new();
                crate::hoist::collect_pattern_var_names(&declarator.id, &mut names);
                for name in names {
                    visitor.record_export(Some(name.clone()), Some(name), None);
                }
            }
        }
        oxc_ast::ast::Declaration::FunctionDeclaration(function) => {
            if let Some(id) = &function.id {
                let name = id.name.as_str().to_string();
                visitor.record_export(Some(name.clone()), Some(name), None);
            }
        }
        oxc_ast::ast::Declaration::ClassDeclaration(class) => {
            if let Some(id) = &class.id {
                let name = id.name.as_str().to_string();
                visitor.record_export(Some(name.clone()), Some(name), None);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compile_module_program, compile_script_source};
    use otter_bytecode::SpanEntry;
    use otter_syntax::{SourceKind as SyntaxSourceKind, with_program};

    #[test]
    fn aliases_and_reexports_use_the_same_static_edge_before_dynamic_literals() {
        let src = r#"
            import("./lazy.ts");
            import { value, other as alias } from "./other.ts";
            export { value as renamed } from "./other.ts";
            export const answer = alias;
        "#;
        let compiled = with_program(src, SyntaxSourceKind::TypeScript, |program| {
            let mut analysis = analyze_module(program)?;
            assert_eq!(analysis.requests.len(), 2);
            analysis.requests[0].target = Some("file:///test/other.ts".into());
            compile_module_program(
                program,
                SyntaxSourceKind::TypeScript,
                analysis,
                "file:///test/main.ts",
                crate::CompileOptions::Lazy,
            )
        })
        .unwrap()
        .unwrap();
        let group = compiled
            .bytecode
            .requests_for(&compiled.metadata.source_url)
            .unwrap();
        assert_eq!(group.edges[0].specifier.as_ref(), "./other.ts");
        assert_eq!(group.edges[1].kind, ModuleRequestKind::Dynamic);
        assert!(group.edges[1].target.is_none());
        assert_eq!(group.bindings.len(), 2);
        assert!(group.bindings.iter().all(|binding| binding.request == 0));
        assert_eq!(compiled.metadata.exports[0].from, Some(0));
        assert_eq!(
            compiled.metadata.exports[1].local.as_deref(),
            Some("answer")
        );
    }

    #[test]
    fn source_map_preserves_empty_function_slots_and_shares_encoded_spans() {
        let mut bytecode = compile_script_source(
            "function add(a, b) { return a + b; } add(20, 22);",
            SyntaxSourceKind::JavaScript,
            "file:///compact.js",
        )
        .unwrap();
        bytecode.functions[0].spans = SpanTable::default();
        let metadata = CompiledModuleMetadata::span_only_from_bytecode(&bytecode).unwrap();
        assert_eq!(metadata.function_spans.len(), bytecode.functions.len());
        for function in &bytecode.functions {
            let recorded = &metadata.function_spans[function.id as usize];
            assert!(std::ptr::eq(recorded.as_bytes(), function.spans.as_bytes()));
        }
        let encoded = serde_json::to_vec(&metadata).unwrap();
        assert_eq!(
            serde_json::from_slice::<CompiledModuleMetadata>(&encoded).unwrap(),
            metadata
        );
    }

    #[test]
    fn budget_includes_url_slots_and_encoded_spans() {
        let mut bytecode =
            compile_script_source("0;", SyntaxSourceKind::JavaScript, "file:///seed.js").unwrap();
        bytecode.functions[0].spans = (0..2048_u32)
            .map(|pc| SpanEntry {
                pc,
                span: (pc, pc + 1),
            })
            .collect();
        let size = bytecode.module.len()
            + size_of::<SpanTable>()
            + bytecode.functions[0].spans.as_bytes().len();
        assert!(
            CompiledModuleMetadata::span_only_from_bytecode_with_budget(&bytecode, size).is_ok()
        );
        assert!(matches!(
            CompiledModuleMetadata::span_only_from_bytecode_with_budget(&bytecode, size - 1),
            Err(CompileError::MetadataLimit { requested_bytes, .. }) if requested_bytes == size
        ));
    }
}
