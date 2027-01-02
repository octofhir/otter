//! Requests to the host compiler and first-call publication of lazy bodies.
//!
//! A chunk can carry lazy records ([`otter_bytecode::LazyFunction`]): a
//! function's call-visible shape with a placeholder body. The first
//! activation of one stops before its body runs; the host's
//! [`SourceCompiler`] compiles the body against the closure's context
//! chain, the body links as a chunk of its own whose function 0 answers to
//! the record's id, and the creating chunk forwards the id there. The
//! activation then re-enters as a tail call, so the frame the body runs in
//! has the body's own layout.
//!
//! # Contents
//! - [`SourceCompiler`] borrows live facts and returns admitted code.
//! - `Interpreter::compile_lazy_body` — request, link and forward one record.
//!
//! # Invariants
//! - A failed link preserves the resource error and leaves the record retryable.
//! - After publication every resolution of the record id
//!   reaches the compiled body (`ExecutionContext::for_function`).
//! - The interpreter publishes the body layout and any nested functions
//!   before the creator forwards its record. No old owner survives the switch.
//! - The body inherits its creator's directory and source registry. Its spans
//!   and [[SourceText]] ranges index the same text. Cached bodies retain
//!   final literal values, including the original WTF-16 code units.
//!
//! # See also
//! - `crate::code_space::CodeSpace::link_lazy_body`
//! - `crate::interp::call_dispatch` for the first-entry interception.

use otter_bytecode::{EvalGoal, LazyCompileRequest, VerifiedBytecodeModule};
use otter_resource::{ResourceAccount, SourceCompileScope};

use crate::execution_context::ResolvedFunction;
use crate::{Interpreter, Value, VmError};

/// Preserve the difference between a guest syntax error and a rejected
/// compiler artifact. A verifier failure cannot be caught as a SyntaxError.
#[derive(Debug)]
pub enum CompileFailure {
    /// Host compilation input exceeded its resource allowance.
    Resource(otter_resource::ResourceError),
    /// Retaining source text failed after a successful compile.
    Source(otter_resource::SharedSourceError),
    /// Parser or lowering diagnostic.
    Syntax(String),
    /// A producer returned structurally invalid bytecode.
    InvalidBytecode(otter_bytecode::BytecodeVerifyError),
}

/// Compile dynamic source without entering the current isolate.
pub trait SourceCompiler: Send + Sync {
    /// Compile a script or eval string. An empty completion needs no VM entry.
    fn eval(
        &self,
        source: String,
        goal: EvalGoal<'_>,
        account: &ResourceAccount,
    ) -> Result<Option<CompiledSource>, CompileFailure>;

    /// Compile coerced constructor arguments. Only reusable parse sites may
    /// share the resulting linked chunk between constructor calls.
    fn function(
        &self,
        kind: otter_bytecode::DynamicFunctionKind,
        params: &str,
        body: &str,
        account: &ResourceAccount,
    ) -> Result<(CompiledSource, bool), CompileFailure>;

    /// Lower one live closure against its defining source.
    fn lazy(
        &self,
        input: LazyCompileRequest<'_>,
        account: &ResourceAccount,
    ) -> Result<VerifiedBytecodeModule, CompileFailure>;
}

/// One verified entry and the exact admitted text its ranges address.
#[derive(Debug)]
pub struct CompiledSource {
    /// Immutable code admitted by the host.
    pub module: VerifiedBytecodeModule,
    /// Keeps any borrowed parser work alive through nested execution.
    pub scope: SourceCompileScope,
    /// First-line prefix excluded from diagnostics.
    pub prologue: u32,
    /// Parser input encoded lone UTF-16 surrogates.
    pub escaped: bool,
}

impl Interpreter {
    /// Install the host compiler used for every source request from running code.
    pub fn set_source_compiler(&mut self, compiler: Option<std::sync::Arc<dyn SourceCompiler>>) {
        self.source_compiler = compiler;
    }

    pub(crate) fn source_compiler(&self) -> Result<&dyn SourceCompiler, VmError> {
        self.source_compiler.as_deref().ok_or_else(|| {
            self.err_syntax("dynamic code is disabled (no compiler installed)".into())
        })
    }

    pub(crate) fn compile_error(&self, failure: CompileFailure) -> VmError {
        match failure {
            CompileFailure::Source(error) => self.err_owned_source(error),
            CompileFailure::Resource(error) => self.err_resource(error),
            CompileFailure::Syntax(message) => self.err_syntax(message.into()),
            CompileFailure::InvalidBytecode(error) => self.err_link(error.into()),
        }
    }

    pub(crate) fn link_source(
        &mut self,
        compiled: CompiledSource,
    ) -> Result<(crate::ExecutionContext, SourceCompileScope), VmError> {
        let CompiledSource {
            module,
            scope,
            prologue,
            escaped,
        } = compiled;
        let sources = crate::source_registry::SourceRegistry::for_script(
            &module,
            &module.module().module,
            scope.source().clone(),
            prologue,
            escaped,
            &self.resource_account,
        )
        .map_err(|error| self.err_resource(error))?;
        let context = self
            .link_evictable_verified_module(module, sources)
            .map_err(|error| self.err_link(error))?;
        Ok((context, scope))
    }

    /// Compile the body of lazy record `entry`, created over the
    /// context `closure_context`, link it and forward the record to it.
    ///
    /// # Errors
    /// A SyntaxError when the host cannot compile the body; a link failure
    /// as its VM error.
    pub(crate) fn compile_lazy_body(
        &mut self,
        entry: &ResolvedFunction<'_>,
        closure_context: Value,
    ) -> Result<(), VmError> {
        let context = &*entry.owner;
        let record = entry.source();
        let function_id = entry.id;
        let mut chain = self.eval_caller_chain(context, closure_context)?;
        let url = entry.module_url();
        let source = context.defining_source(url).ok_or_else(|| {
            self.err_syntax(
                format!(
                    "no source for the body of `{}` ({url}, chunk {})",
                    record.name,
                    context.module_name()
                )
                .into(),
            )
        })?;
        // Lazy chunks own their code. The original linked unit keeps the
        // module tables even for a body nested several chunks deep.
        let owner = context.module_owner();
        let module = owner.linked_module();
        let imports = context
            .executable_module()
            .imports
            .get()
            .and_then(|table| table.for_source(url));
        chain.imports = imports.map(|table| table.bindings.clone());
        let body = self
            .source_compiler()?
            .lazy(
                LazyCompileRequest {
                    source,
                    escaped: context.sources().is_escaped(),
                    module_url: url,
                    function: record,
                    chain: &chain,
                    script_lexicals: module.script_lexicals(),
                },
                &self.resource_account,
            )
            .map_err(|e| self.compile_error(e))?;
        let linked = context
            .space()
            .link_lazy_body(
                body,
                context.sources().clone(),
                &self.resource_account,
                function_id,
            )
            .map_err(|error| self.err_link(error))?;
        let linked = self.finish_linked_module(linked);
        linked.executable_module().inherit_imports(imports)?;
        entry.publish_lazy_body(linked.function_base());
        self.owner_cache.get_mut().forget(function_id);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) struct FixtureCompiler<F>(pub F);

#[cfg(test)]
impl<F: Fn(&str) -> otter_bytecode::BytecodeModule + Send + Sync> SourceCompiler
    for FixtureCompiler<F>
{
    fn eval(
        &self,
        text: String,
        _: EvalGoal<'_>,
        account: &ResourceAccount,
    ) -> Result<Option<CompiledSource>, CompileFailure> {
        let module =
            VerifiedBytecodeModule::new(self.0(&text)).map_err(CompileFailure::InvalidBytecode)?;
        let source =
            otter_resource::SharedSource::admit(account, text).map_err(CompileFailure::Source)?;
        Ok(Some(CompiledSource {
            module,
            scope: SourceCompileScope::new(source),
            escaped: false,
            prologue: 0,
        }))
    }
    fn function(
        &self,
        _: otter_bytecode::DynamicFunctionKind,
        _: &str,
        body: &str,
        account: &ResourceAccount,
    ) -> Result<(CompiledSource, bool), CompileFailure> {
        Ok((
            self.eval(body.into(), EvalGoal::Indirect, account)?
                .unwrap(),
            false,
        ))
    }
    fn lazy(
        &self,
        _: LazyCompileRequest<'_>,
        _: &ResourceAccount,
    ) -> Result<VerifiedBytecodeModule, CompileFailure> {
        unreachable!("eager bytecode fixture")
    }
}
