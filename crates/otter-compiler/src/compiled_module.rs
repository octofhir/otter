//! Compiler-owned runtime boundary metadata.
//!
//! `BytecodeModule` remains the VM execution payload. This module owns the
//! source map and export declarations used by the runtime. The request
//! table moves into bytecode together with the local import bindings.
//!
//! # Contents
//! - [`CompiledModule`] wraps VM bytecode with [`CompiledModuleMetadata`].
//! - Source maps share immutable bytecode tables indexed by local function id.
//! - [`CompiledExport`] belongs only to the unlinked fragment.
//!   Linking retains source maps without carrying export syntax into the VM.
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
//! - [`crate::ModuleAnalysis::compile`]
//! - [`otter_bytecode::ModuleRequests`] owns the final edges and bindings.

use std::sync::Arc;

use otter_bytecode::{BytecodeModule, SourceKind as BytecodeSourceKind, SpanTable};
use serde::{Deserialize, Serialize};

use crate::CompileError;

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
    /// Source-local exports, consumed before executable code is published.
    pub exports: Vec<CompiledExport>,
}

impl CompiledModule {
    /// Build a compiled module from bytecode and compiler metadata.
    #[must_use]
    pub const fn new(bytecode: BytecodeModule, metadata: CompiledModuleMetadata) -> Self {
        Self {
            bytecode,
            metadata,
            exports: Vec::new(),
        }
    }

    /// Build a compiled module whose metadata is derived from bytecode spans.
    ///
    /// # Errors
    /// Returns [`CompileError::MetadataLimit`] when the compact source-map DTO
    /// exceeds its hard budget, or [`CompileError::MetadataAllocation`] when a
    /// bounded reservation fails.
    pub fn from_bytecode(bytecode: BytecodeModule) -> Result<Self, CompileError> {
        let metadata = CompiledModuleMetadata::span_only_from_bytecode(&bytecode)?;
        Ok(Self::new(bytecode, metadata))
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
}

impl Default for CompiledModuleMetadata {
    fn default() -> Self {
        Self {
            source_url: String::new(),
            source_kind: BytecodeSourceKind::JavaScript,
            function_spans: Arc::default(),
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
        })
    }
}

/// A source binding after declaration analysis. All indices refer to
/// the fragment's own requests, before host URL resolution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompiledExport {
    /// One live environment slot, possibly published under several names.
    Local {
        /// Public name.
        name: String,
        /// Index in the defining module’s root lexical context.
        slot: u16,
    },
    /// A named re-export, including aliases of local imports.
    Forward {
        /// Public name.
        name: String,
        /// Eager source edge.
        request: u32,
        /// Name in the target's namespace.
        imported: String,
    },
    /// An exported namespace retains the request's phase.
    Namespace {
        /// Public name.
        name: String,
        /// Eager or deferred source edge.
        request: u32,
    },
    /// Plain export-star. A quoted "*" is an ordinary name.
    Star {
        /// Eager source edge.
        request: u32,
    },
}

impl CompiledExport {
    /// Validate a cached export before indexing a dependency.
    #[must_use]
    pub fn valid_for(&self, module: &BytecodeModule) -> bool {
        let group = module.module_resolutions.first();
        use otter_bytecode::ModuleRequestKind;
        let edge = |request: u32| {
            group
                .and_then(|g| g.edges.get(request as usize))
                .map(|e| e.kind)
        };
        match self {
            Self::Local { slot, .. } => module
                .functions
                .first()
                .filter(|init| init.module_plan.is_some())
                .and_then(|init| init.scopes.first())
                .filter(|scope| scope.kind == otter_bytecode::ScopeKind::Module)
                .and_then(|scope| scope.slots.get(usize::from(*slot)))
                .is_some_and(|descriptor| descriptor.exported),
            Self::Forward { request, .. } | Self::Star { request } => {
                edge(*request) == Some(ModuleRequestKind::Eager)
            }
            Self::Namespace { request, .. } => matches!(
                edge(*request),
                Some(ModuleRequestKind::Eager | ModuleRequestKind::Deferred)
            ),
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{analyze_module, compile_script_source};
    use otter_bytecode::ModuleRequestKind;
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
            let analysis = analyze_module(program, SyntaxSourceKind::TypeScript)?;
            assert_eq!(analysis.requests().len(), 2);
            analysis.compile("file:///test/main.ts", crate::CompileOptions::Lazy)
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
        assert!(matches!(&compiled.exports[..], [
            CompiledExport::Forward{name,request:0,imported}, CompiledExport::Local{name:public,slot:0}
        ] if name=="renamed" && imported=="value" && public=="answer"));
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
