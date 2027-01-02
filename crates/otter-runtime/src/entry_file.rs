//! File-entry routing and source-owned CommonJS execution.
//!
//! # Contents
//! - `Runtime::prepare_file` selects the goal for execution, checking and dumps.
//! - `Runtime::run_commonjs_file` enters one scoped native load and checkpoint.
//! - `Runtime::run_builtin_main` starts a builtin as the run's main program
//!   through that same entry, the way Node starts its `internal/main/*`.
//!
//! # Invariants
//! - File/source classification and capability policy retain their existing
//!   owners. Scripts and modules enter their real admitted context only while
//!   executing; a file-entry result retains no executable context.
//! - CommonJS entry starts with no source context. Each wrapper is compiled
//!   and linked once by the normal CommonJS loader, and calls resolve its exact
//!   FunctionID/source owner. No empty bootstrap module is linked for dispatch.
//! - A builtin main is the runtime's own load, so it may be an internal
//!   builtin; no module of the program's own, and no `require` user code can
//!   reach, stands between the host and it.
//! - Compiler syntax errors keep their compiler diagnostic; exits keep their
//!   actual code. Other native completions transfer their existing pending
//!   detail/frames through the canonical projector before any uncaught handler.
//!   Fatal or escaping OOM never enters handlers or a checkpoint.
//! - The CommonJS loader's guarded record rollback compares ordinary data
//!   slots without invoking accessors or Proxy traps. The pending throw and
//!   owned completed-failure provenance stay rooted through metadata cleanup.
//!
//! # See also
//! - `crate::commonjs` owns module records, wrappers and the require cache.
//! - `crate::checkpoint` owns completed-failure checkpoint admission.
//! - `crate::worker` owns FIFO entry readiness and message delivery.

use super::*;

/// A file has one grammar, independent of what the caller wants to do with it.
/// CommonJS must enter through its normal wrapper and module record.
pub(super) enum FileEntry {
    Module(Box<module_graph::LinkedProgram>),
    Script(SourceInput, Box<CompiledModule>),
    CommonJs(SourceInput),
}

impl Runtime {
    pub(crate) fn run_file_inner(
        &mut self,
        path: impl AsRef<Path>,
    ) -> Result<ExecutionResult, OtterError> {
        let path = path.as_ref();
        self.with_direct_timeout(|runtime| {
            let start = std::time::Instant::now();
            match runtime.prepare_file(path, LAZY_FUNCTIONS)? {
                FileEntry::Module(linked) => runtime
                    .execute_linked_module(*linked, start, None)
                    .map(|(result, _)| result),
                FileEntry::CommonJs(source) => runtime.run_commonjs_file(path, source),
                FileEntry::Script(source, compiled) => {
                    let specifier = path.to_string_lossy();
                    let module = otter_bytecode::VerifiedBytecodeModule::for_script(
                        compiled.bytecode,
                        &specifier,
                    )?;
                    let context = runtime.link_script(
                        module,
                        source,
                        &specifier,
                        &compiled.metadata,
                        None,
                    )?;
                    runtime
                        .run_linked_script_with_context_since(context, start)
                        .map(|(result, _)| result)
                }
            }
        })
    }

    pub(super) fn prepare_file(
        &self,
        path: &Path,
        policy: otter_compiler::CompileOptions,
    ) -> Result<FileEntry, OtterError> {
        use module_loader::LoaderPackageType;
        let loader = self.module_loader_for_entry(path);
        let package = match path.extension().and_then(|ext| ext.to_str()) {
            Some("mjs" | "mts") => Some(LoaderPackageType::Module),
            Some("cjs" | "cts") => Some(LoaderPackageType::CommonJs),
            Some("js" | "ts" | "jsx" | "tsx") => loader.package_type_for_path(path),
            _ => None,
        };
        if package == Some(LoaderPackageType::Module) {
            let linked = module_graph::load_program_interruptible(
                &loader,
                path,
                self.interp.interrupt_handle(),
            )
            .map_err(map_graph_error)?;
            return Ok(FileEntry::Module(Box::new(linked)));
        }
        let source = SourceInput::from_path(path)?;
        let specifier = path.to_string_lossy();
        let explicit = package == Some(LoaderPackageType::CommonJs);
        let commonjs = self.config.commonjs_enabled
            && (matches!(
                source.kind,
                SourceKind::JavaScript | SourceKind::JavaScriptJsx
            ) || (explicit && source.kind == SourceKind::TypeScript));
        if explicit {
            if commonjs {
                return Ok(FileEntry::CommonJs(source));
            }
            let compiled = self.compile_source_with_policy(&source, &specifier, policy)?;
            return Ok(FileEntry::Script(source, Box::new(compiled)));
        }

        // The AST borrows the file until this callback returns. Finish the graph
        // only after dropping the arena and its compiler input reservation.
        enum Parsed {
            Module(Box<module_graph::ModuleGraphBuilder>),
            Script(Box<CompiledModule>),
            CommonJs,
        }
        let input = self
            .config
            .resource_account
            .reserve_compilation(&source.text)?;
        let parsed = otter_syntax::with_file_program(
            &source.text,
            source.kind,
            false,
            |program, is_module| {
                if is_module {
                    let graph = module_graph::ModuleGraphBuilder::parsed_entry(
                        &loader,
                        path,
                        source.kind,
                        program,
                        self.interp.interrupt_handle(),
                    )
                    .map_err(map_graph_error)?;
                    return Ok(Parsed::Module(Box::new(graph)));
                }
                if commonjs {
                    return Ok(Parsed::CommonJs);
                }
                let compiled =
                    self.compile_script_input(&source, &specifier, policy, Some(program))?;
                Ok::<_, OtterError>(Parsed::Script(Box::new(compiled)))
            },
        );
        drop(input);
        let parsed = match parsed {
            Ok((result, _)) => result?,
            // A wrapper can accept syntax rejected at module scope (e.g. return).
            Err(_) if commonjs => return Ok(FileEntry::CommonJs(source)),
            Err(error) => return Err(map_syntax_error(error, &specifier)),
        };
        match parsed {
            Parsed::Module(graph) => graph
                .finish_file(&loader, source.text)
                .map(|linked| FileEntry::Module(Box::new(linked)))
                .map_err(map_graph_error),
            Parsed::Script(compiled) => Ok(FileEntry::Script(source, compiled)),
            Parsed::CommonJs => Ok(FileEntry::CommonJs(source)),
        }
    }

    pub(super) fn run_commonjs_file(
        &mut self,
        path: &Path,
        source: SourceInput,
    ) -> Result<ExecutionResult, OtterError> {
        let start = std::time::Instant::now();
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let cfg = std::sync::Arc::clone(&self.commonjs);
        self.run_commonjs_entry(start, |ctx| {
            commonjs::cjs_instantiate_file(ctx, &cfg, &abs, &source.text).map(|_| ())
        })
    }

    /// Start the builtin `builtin` as this run's main program, as Node starts
    /// `internal/main/test_runner` for `--test`.
    pub(crate) fn run_builtin_main(
        &mut self,
        builtin: &str,
    ) -> Result<ExecutionResult, OtterError> {
        let start = std::time::Instant::now();
        let cfg = std::sync::Arc::clone(&self.commonjs);
        self.run_commonjs_entry(start, |ctx| {
            ctx.scope(|mut scope| {
                commonjs::cjs_load_builtin(&mut scope, &cfg, builtin)?
                    .map(|_| ())
                    .ok_or_else(|| {
                        runtime_type_error("main", format!("no builtin module named '{builtin}'"))
                    })
            })
        })
    }

    /// Run one CommonJS entry `load` as a fresh scoped native load, then
    /// settle its failure, its microtasks and its exit code as a program's.
    fn run_commonjs_entry(
        &mut self,
        start: std::time::Instant,
        load: impl FnOnce(&mut otter_vm::NativeCtx<'_>) -> Result<(), otter_vm::NativeError>,
    ) -> Result<ExecutionResult, OtterError> {
        let load = otter_vm::NativeCtx::with_host_context(
            &mut self.interp,
            otter_vm::NativeCallInfo::default_call(),
            None,
            |ctx| {
                // This is one fresh entry, not nested require re-entry.
                ctx.clear_pending_error();
                load(ctx)
            },
        );
        if let Err(error) = load {
            if let Some(code) = error.exit_code() {
                let result = ExecutionResult::from_exit_code(code, start.elapsed());
                return Ok(self.attach_execution_stats(result));
            }
            let error = match error {
                otter_vm::NativeError::SyntaxError { reason, .. } => {
                    // The wrapper compiler owns this diagnostic. It is not
                    // a fabricated throw or an internal loader failure.
                    return Err(OtterError::Internal {
                        code: DiagnosticCode::SyntaxError.as_str().to_owned(),
                        message: reason,
                    });
                }
                error => error,
            };
            let failure = otter_vm::NativeCtx::with_host_context(
                &mut self.interp,
                otter_vm::NativeCallInfo::default_call(),
                None,
                |ctx| ctx.take_native_error(error),
            );
            if checkpoint::stops(&failure.error) {
                return Err(map_vm_error(failure));
            }
            if !self.dispatch_uncaught_exception(None)? {
                return Err(enrich_runtime_diagnostic_with_cause(
                    &mut self.interp,
                    map_vm_error(failure),
                ));
            }
        }
        if let Err(error) = self.drain_microtasks_dispatching_uncaught() {
            if let otter_vm::VmError::Exit { code } = error.error {
                let result = ExecutionResult::from_exit_code(code, start.elapsed());
                return Ok(self.attach_execution_stats(result));
            }
            return Err(enrich_runtime_diagnostic_with_cause(
                &mut self.interp,
                map_vm_error(error),
            ));
        }
        let result = ExecutionResult::from_vm_value(
            otter_vm::Value::undefined(),
            start.elapsed(),
            self.interp.gc_heap_mut(),
        )
        .with_exit_code(process::exit_code(&self.interp));
        Ok(self.attach_execution_stats(result))
    }
}

#[cfg(test)]
mod tests;
