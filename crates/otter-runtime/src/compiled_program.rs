//! Runtime-owned compiled program dump contract.
//!
//! The compiler emits [`otter_compiler::CompiledModule`] for one loaded source.
//! The runtime may link many compiled modules into one VM
//! [`otter_bytecode::BytecodeModule`]. This module owns the public dump DTO for
//! that runtime result: linked bytecode plus the per-source compiler metadata
//! retained for diagnostics and tooling.
//!
//! # Contents
//! - [`CompiledProgram`] — bytecode plus per-source metadata.
//! - constructors for script and linked-module graph outputs.
//!
//! # Invariants
//! - The bytecode field is the exact VM payload used for execution or checking.
//! - Metadata remains per original source module and is not reconstructed from
//!   linked bytecode after the fact.
//! - DTO fields are owned, serializable, and boundary-safe.
//!
//! # See also
//! - [`crate::module_graph::LinkedProgram`]
//! - [`otter_compiler::CompiledModule`]

use otter_bytecode::BytecodeModule;
use otter_compiler::{CompiledModule, CompiledModuleMetadata};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::module_graph::LinkedProgram;
use crate::{OtterError, Runtime, SourceInput, entry_file::FileEntry};

/// Runtime-compiled program ready for bytecode dumps or tooling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledProgram {
    /// VM bytecode payload.
    #[serde(flatten)]
    pub bytecode: BytecodeModule,
    /// Canonical entry module URL for graph-shaped programs.
    pub entry_url: Option<String>,
    /// Compiler metadata for every source module represented by `bytecode`.
    pub metadata: Vec<CompiledModuleMetadata>,
    /// Host modules in installation order. They have no bytecode.
    pub hosts: Vec<String>,
    /// Linked export destinations and pending host requests, per module URL.
    pub resolved_exports: BTreeMap<String, crate::module_graph::LinkedExports>,
}

impl CompiledProgram {
    /// Build a program from one script-shaped compiler output.
    #[must_use]
    pub fn from_compiled_module(compiled: CompiledModule) -> Self {
        Self {
            bytecode: compiled.bytecode,
            entry_url: None,
            metadata: vec![compiled.metadata],
            hosts: Vec::new(),
            resolved_exports: BTreeMap::new(),
        }
    }

    /// Build a program from a linked module graph.
    #[must_use]
    pub fn from_linked_program(linked: LinkedProgram) -> Self {
        Self {
            bytecode: linked.module.into_module(),
            entry_url: Some(linked.entry_url),
            metadata: linked.metadata,
            hosts: linked.hosts,
            resolved_exports: linked.resolved_exports,
        }
    }
}

impl Runtime {
    /// Compile-and-dump a file through the same script/module/CommonJS
    /// routing used by [`Self::run_file`](crate::Runtime::run_file): a
    /// CommonJS file dumps the module wrapper function a run executes.
    ///
    /// Module-shaped inputs use the runtime module loader and package graph,
    /// then return the linked bytecode plus per-source compiler metadata.
    /// Script-shaped inputs return a single-module compiled program.
    ///
    /// # Errors
    /// See [`OtterError`] variants.
    pub fn dump_file(
        &mut self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<CompiledProgram, OtterError> {
        let path = path.as_ref();
        match self.prepare_file(path, otter_compiler::CompileOptions::Eager)? {
            FileEntry::Module(linked) => {
                for metadata in &linked.metadata {
                    self.source_maps.record_compiled_metadata(metadata.clone());
                }
                Ok(CompiledProgram::from_linked_program(*linked))
            }
            FileEntry::CommonJs(source) => self.dump_commonjs(&source, &path.to_string_lossy()),
            FileEntry::Script(_, compiled) => Ok(CompiledProgram::from_compiled_module(*compiled)),
        }
    }

    /// The CommonJS wrapper function as a run compiles it, with every
    /// function body compiled rather than left to its first call.
    fn dump_commonjs(
        &self,
        source: &SourceInput,
        specifier: &str,
    ) -> Result<CompiledProgram, OtterError> {
        let wrapped = otter_compiler::commonjs::wrapper_source(&source.text);
        let _input = self.config.resource_account.reserve_compilation(&wrapped)?;
        let module = otter_compiler::compile_commonjs(
            otter_compiler::CompileSource::Standalone(&wrapped),
            if source.kind == otter_syntax::SourceKind::TypeScript {
                otter_syntax::SourceKind::TypeScript
            } else {
                otter_syntax::SourceKind::JavaScript
            },
            specifier,
            otter_compiler::CompileOptions::default(),
        )
        .map_err(|err| crate::map_compile_error(err, specifier))?;
        CompiledModule::from_bytecode(module)
            .map(CompiledProgram::from_compiled_module)
            .map_err(|err| crate::map_compile_error(err, specifier))
    }
}
