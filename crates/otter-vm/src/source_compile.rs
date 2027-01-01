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
//! - [`CompileRequest`] borrows live facts. [`SourceCompiler`] returns admitted code.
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
use otter_resource::CompileSource;

use crate::execution_context::ResolvedFunction;
use crate::{Interpreter, Value, VmError};

/// Preserve the difference between a guest syntax error and a rejected
/// compiler artifact. A verifier failure cannot be caught as a SyntaxError.
#[derive(Debug)]
pub enum CompileFailure {
    /// Host compilation input exceeded its resource allowance.
    Resource(otter_resource::ResourceError),
    /// Parser or lowering diagnostic.
    Syntax(String),
    /// A producer returned structurally invalid bytecode.
    InvalidBytecode(otter_bytecode::BytecodeVerifyError),
}

/// Compile dynamic source without entering the current isolate.
pub type SourceCompiler = std::sync::Arc<
    dyn Fn(
            CompileRequest<'_>,
            &otter_resource::ResourceAccount,
        ) -> Result<VerifiedBytecodeModule, CompileFailure>
        + Send
        + Sync,
>;

/// Mutually exclusive requests to the host compilation hook.
#[derive(Debug)]
pub enum CompileRequest<'a> {
    /// Eval and constructed functions use the caller facts of their goal.
    Eval {
        /// Parser input and, when admitted, the exact source owner.
        input: CompileSource<'a>,
        /// Dynamic source semantics, including direct caller facts.
        goal: EvalGoal<'a>,
    },
    /// First use of an already linked lazy function record.
    Lazy(LazyCompileRequest<'a>),
    /// A file wrapped at run time.
    CommonJsFile {
        /// Wrapped file source, including its prologue.
        source: &'a str,
        /// Canonical file URL.
        url: &'a str,
        /// Language of the wrapped body.
        kind: otter_bytecode::SourceKind,
    },
    /// A wrapper already compiled into the product image.
    Embedded {
        /// Build-produced wrapper.
        unit: &'static crate::EmbeddedCommonJs,
        /// Name under which the wrapper is loaded.
        url: &'a str,
    },
}

impl Interpreter {
    /// Install the host compiler used for every source request from running code.
    pub fn set_source_compiler(&mut self, compiler: Option<SourceCompiler>) {
        self.source_compiler = compiler;
    }

    pub(crate) fn compile_source(
        &self,
        request: CompileRequest<'_>,
    ) -> Result<VerifiedBytecodeModule, VmError> {
        let compiler = self.source_compiler.as_ref().ok_or_else(|| {
            self.err_syntax("dynamic code is disabled (no compiler installed)".into())
        })?;
        compiler(request, &self.resource_account).map_err(|failure| match failure {
            CompileFailure::Resource(error) => self.err_resource(error),
            CompileFailure::Syntax(message) => self.err_syntax(message.into()),
            CompileFailure::InvalidBytecode(error) => self.err_link(error.into()),
        })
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
        let chain = self.eval_caller_chain(context, closure_context)?;
        let module = context.linked_module();
        let url = entry.module_url();
        let source = match context.sources().get(url) {
            Some(source) => source.text(),
            None => module.function_source.as_deref().ok_or_else(|| {
                self.err_syntax(
                    format!(
                        "no source for the body of `{}` ({url}, chunk {})",
                        record.name,
                        context.module_name()
                    )
                    .into(),
                )
            })?,
        };
        // Lazy chunks own their code. The original linked unit keeps the
        // module tables even for a body nested several chunks deep.
        let owner = context.module_owner();
        let module = owner.linked_module();
        let body = self.compile_source(CompileRequest::Lazy(LazyCompileRequest {
            source,
            escaped: context.sources().is_escaped(),
            module_url: url,
            function: record,
            chain: &chain,
            environment: module.lazy_environment_for(url),
            resolutions: module.resolutions_for(url),
        }))?;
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
        entry.publish_lazy_body(linked.function_base());
        self.owner_cache.get_mut().forget(function_id);
        Ok(())
    }
}
