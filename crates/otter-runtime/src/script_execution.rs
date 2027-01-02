//! Classic script compilation and execution.
//!
//! # Contents
//! Classic scripts, linked bytecode, bootstrap modules and checkpoint handling.
//!
//! # Invariants
//! The template donor can prepare direct handlers before its image is captured.
//! Completion is rooted through the microtask checkpoint.
//!
//! # See also
//! - [`crate::Runtime`] owns the isolate session.

use crate::*;

impl Runtime {
    /// Compile and execute `source` as a script.
    ///
    /// # Errors
    /// See [`OtterError`] variants.
    pub fn run_script(
        &mut self,
        source: SourceInput,
        specifier: &str,
    ) -> Result<ExecutionResult, OtterError> {
        self.run_script_with_policy(source, specifier, LAZY_FUNCTIONS)
    }

    pub(super) fn run_script_with_policy(
        &mut self,
        source: SourceInput,
        specifier: &str,
        policy: otter_compiler::CompileOptions,
    ) -> Result<ExecutionResult, OtterError> {
        self.interp.begin_jit_debug_capture();
        self.with_direct_timeout(move |runtime| {
            runtime.run_script_with_context_unbounded(source, specifier, policy)
        })
        .map(|(result, _)| self.attach_jit_debug_report(result))
    }

    /// Run a script while retaining partial JIT diagnostics on abrupt failure.
    pub fn run_script_with_diagnostics(
        &mut self,
        source: SourceInput,
        specifier: &str,
    ) -> ExecutionAttempt {
        let result = self.run_script(source, specifier);
        self.finish_jit_debug_attempt(result)
    }

    /// Run a classic script and return the execution context used for later
    /// host-driven events in the same page/realm.
    ///
    /// Browser embedders retain the owned [`RuntimeExecutionContext`] beside
    /// the document and pass it to [`Self::run_native_event`] for pointer,
    /// keyboard, storage, and broadcast tasks. The context contains no borrow
    /// of the runtime; all actual VM access still requires `&mut Runtime` on
    /// the isolate's owning thread.
    ///
    /// # Errors
    /// See [`OtterError`] variants.
    pub fn run_script_with_context(
        &mut self,
        source: SourceInput,
        specifier: &str,
    ) -> Result<(ExecutionResult, ExecutionContext), OtterError> {
        self.with_direct_timeout(move |runtime| {
            runtime.run_script_with_context_unbounded(source, specifier, LAZY_FUNCTIONS)
        })
    }

    fn run_script_with_context_unbounded(
        &mut self,
        source: SourceInput,
        specifier: &str,
        policy: otter_compiler::CompileOptions,
    ) -> Result<(ExecutionResult, ExecutionContext), OtterError> {
        let start = std::time::Instant::now();
        let context = self.link_classic_script(source, specifier, policy)?;
        self.run_linked_script_with_context_since(context, start)
    }

    pub(super) fn link_classic_script(
        &mut self,
        source: SourceInput,
        specifier: &str,
        policy: otter_compiler::CompileOptions,
    ) -> Result<ExecutionContext, OtterError> {
        let compiled = self.compile_source_with_policy(&source, specifier, policy)?;
        let module =
            otter_bytecode::VerifiedBytecodeModule::for_script(compiled.bytecode, specifier)?;
        self.link_script(module, source, specifier, &compiled.metadata, None)
    }

    /// Execute a classic script up to the host microtask checkpoint. Discard
    /// the completion value and leave queued jobs and dynamic imports pending
    /// for [`Self::run_microtasks`], including after a script exception.
    ///
    /// # Errors
    /// Reports compile, execution, interruption and explicit exit errors.
    pub fn run_script_deferred(
        &mut self,
        source: SourceInput,
        specifier: &str,
    ) -> Result<(), OtterError> {
        self.with_direct_timeout(move |runtime| {
            let context = runtime.link_classic_script(source, specifier, LAZY_FUNCTIONS)?;
            runtime.interp.run(&context).map(|_| ()).map_err(|error| {
                enrich_runtime_diagnostic_with_cause(&mut runtime.interp, map_vm_error(error))
            })
        })
    }

    pub(super) fn run_linked_script_with_context_since(
        &mut self,
        context: ExecutionContext,
        start: std::time::Instant,
    ) -> Result<(ExecutionResult, ExecutionContext), OtterError> {
        let outcome = checkpoint::run_rooted(&mut self.interp, &context);
        let result = self.finish_direct_turn(outcome, start)?;
        Ok((self.attach_execution_stats(result), context))
    }
}
