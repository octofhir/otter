//! Evaluation, microtask checkpoints and classic script compilation.
//!
//! # Contents
//! Eval, microtask dispatch, code caching and compile hooks.
//!
//! # Invariants
//! Compilation uses the active session hooks and source metadata.
//!
//! # See also
//! - [`crate::Runtime`] owns the isolate session.

use crate::*;

impl Runtime {
    /// Drain the microtask queue manually. Embedders that want to
    /// step the queue between script runs (or in response to
    /// host-side events) call this directly. Use this after
    /// [`Self::run_script_deferred`] or restoring a microtask checkpoint.
    ///
    /// # Errors
    /// Any `VmError` raised by a microtask propagates as
    /// `OtterError::Runtime`.
    pub fn run_microtasks(&mut self) -> Result<(), OtterError> {
        self.with_direct_timeout(Self::run_microtasks_unbounded)
    }

    /// Consume one queued job. Returns false if empty or already draining.
    /// Newly scheduled jobs follow the original FIFO tail. Call
    /// [`Self::run_microtasks`] to finish rejection reporting, finalization
    /// and dynamic imports before starting another turn.
    ///
    /// # Errors
    /// Propagates the same job failures as [`Self::run_microtasks`].
    pub fn run_one_microtask(&mut self) -> Result<bool, OtterError> {
        self.with_direct_timeout(|runtime| {
            runtime
                .interp
                .run_one_microtask(|ctx, _| uncaught::dispatch(ctx))
                .map_err(map_vm_error)
        })
    }

    pub(super) fn run_microtasks_unbounded(&mut self) -> Result<(), OtterError> {
        if self.interp.microtasks().has_any_pending()
            || self.interp.has_pending_checkpoint_effects()
        {
            // The host loop drains between turns, and a task that throws here
            // is as uncaught as one thrown during evaluation: it gets the same
            // offer to `process` and to any active domain.
            self.drain_microtasks_dispatching_uncaught()
                .map_err(map_vm_error)?;
        }
        // An `import()` made by a timer or an event the host dispatched is
        // owed the same pump a script turn gives it.
        if self.has_queued_direct_imports() {
            self.pump_layer_a_dynamic_imports()?;
        }
        Ok(())
    }

    pub(crate) fn has_queued_direct_imports(&self) -> bool {
        !self.interp.dynamic_import_registry().is_empty()
            && !self
                .layer_a_dynamic_imports
                .lock()
                .expect("layer-a dynamic import queue poisoned")
                .is_empty()
    }

    /// Convenience: run an expression for tooling.
    ///
    /// # Errors
    /// See [`OtterError`] variants.
    pub fn eval(&mut self, source: SourceInput) -> Result<ExecutionResult, OtterError> {
        self.run_script(source, "<eval>")
    }

    /// Run a classic script and hand its completion value to `with_value`.
    ///
    /// [`ExecutionResult`] renders the completion to a `String`, which is
    /// enough for a CLI and useless to an embedder that wants the object
    /// back. This runs the same path — same realm, same `globalThis`,
    /// microtask checkpoint, dynamic-import pump — and then opens a native
    /// context so the caller can read the value with the ordinary
    /// [`otter_vm::NativeCtx`] API.
    ///
    /// The value is rooted across the checkpoint and the import pump, so it
    /// survives the young-generation moves those cause. Inside `with_value`
    /// the ordinary rule applies: it is a raw handle, valid only until the
    /// first allocation. Park it with `ctx.scope` before allocating.
    ///
    /// # Errors
    /// See [`OtterError`] variants.
    pub fn eval_value<R>(
        &mut self,
        source: SourceInput,
        specifier: &str,
        with_value: impl FnOnce(&mut otter_vm::NativeCtx<'_>, otter_vm::Value) -> R,
    ) -> Result<R, OtterError> {
        self.with_direct_timeout(move |runtime| {
            runtime.eval_value_unbounded(source, specifier, with_value)
        })
    }

    pub(super) fn eval_value_unbounded<R>(
        &mut self,
        source: SourceInput,
        specifier: &str,
        with_value: impl FnOnce(&mut otter_vm::NativeCtx<'_>, otter_vm::Value) -> R,
    ) -> Result<R, OtterError> {
        let context = self.link_classic_script(source, specifier, LAZY_FUNCTIONS)?;
        let value = match self.interp.run(&context) {
            Ok(value) => value,
            Err(err) => {
                let mapped = map_vm_error(err);
                return Err(enrich_runtime_diagnostic_with_cause(
                    &mut self.interp,
                    mapped,
                ));
            }
        };
        // Both the checkpoint and the import pump allocate, and the young
        // generation is a moving collector, so the completion cannot stay in
        // a plain local across them.
        let root = self.interp.persistent_root_insert(value);
        let settled = match self.drain_microtasks_dispatching_uncaught() {
            Ok(()) => self.pump_layer_a_dynamic_imports(),
            Err(err) => {
                let mapped = map_vm_error(err);
                Err(enrich_runtime_diagnostic_with_cause(
                    &mut self.interp,
                    mapped,
                ))
            }
        };
        if let Err(err) = settled {
            self.interp.persistent_root_remove(root);
            return Err(err);
        }
        let global_value = otter_vm::Value::object(self.interp.global_this());
        Ok(otter_vm::NativeCtx::with_host_context(
            &mut self.interp,
            otter_vm::NativeCallInfo::call(global_value),
            Some(&context),
            |ctx| {
                let value = ctx
                    .persistent_root_remove(root)
                    .expect("the completion root outlives the checkpoint");
                with_value(ctx, value)
            },
        ))
    }

    /// Evaluate a snippet while retaining partial JIT diagnostics on failure.
    pub fn eval_with_diagnostics(&mut self, source: SourceInput) -> ExecutionAttempt {
        let result = self.eval(source);
        self.finish_jit_debug_attempt(result)
    }

    /// Compile-only: parse + erase + lower without executing.
    ///
    /// # Errors
    /// See [`OtterError`] variants.
    pub fn check(&self, source: SourceInput, specifier: &str) -> Result<(), OtterError> {
        self.compile_source(&source, specifier).map(|_| ())
    }

    /// Compile-and-dump: produce the bytecode module for inspection. Every
    /// function body is compiled, where a run would leave the bodies of
    /// functions not yet called to their first call.
    ///
    /// # Errors
    /// See [`OtterError`] variants.
    pub fn dump(&self, source: SourceInput, specifier: &str) -> Result<CompiledModule, OtterError> {
        self.compile_source_with_policy(&source, specifier, otter_compiler::CompileOptions::Eager)
    }

    pub(super) fn compile_source(
        &self,
        source: &SourceInput,
        specifier: &str,
    ) -> Result<CompiledModule, OtterError> {
        self.compile_source_with_policy(source, specifier, LAZY_FUNCTIONS)
    }

    pub(super) fn compile_source_with_policy(
        &self,
        source: &SourceInput,
        specifier: &str,
        policy: otter_compiler::CompileOptions,
    ) -> Result<CompiledModule, OtterError> {
        let _input = self
            .config
            .resource_account
            .reserve_compilation(&source.text)?;
        self.compile_script_input(source, specifier, policy, None)
    }

    /// The caller holds the input lease. The file router can also supply
    /// the file it just classified under that same lease.
    pub(super) fn compile_script_input(
        &self,
        source: &SourceInput,
        specifier: &str,
        policy: otter_compiler::CompileOptions,
        parsed: Option<otter_compiler::ParsedFile<'_>>,
    ) -> Result<CompiledModule, OtterError> {
        self.scripts_compiled.set(self.scripts_compiled.get() + 1);
        if let Some(hook) = self.config.hooks.compile_hook() {
            hook.compile(RuntimeCompileRequest {
                text: &source.text,
                url: specifier,
                kind: source.kind,
            })
        } else if let Some(file) = parsed {
            file.script(specifier, policy)
                .map_err(|error| map_compile_error(error, specifier))
        } else {
            compile_classic_script(source, specifier, policy)
        }
    }
}
