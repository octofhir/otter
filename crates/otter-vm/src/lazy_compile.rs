//! First-call compile of lazily compiled function bodies.
//!
//! A chunk can carry lazy records ([`otter_bytecode::LazyFunction`]): a
//! function's call-visible shape with a placeholder body. The first
//! activation of one stops before its body runs; the host's
//! [`LazyCompileHook`] compiles the body against the closure's context
//! chain, the body links as a chunk of its own whose function 0 answers to
//! the record's id, and the creating chunk forwards the id there. The
//! activation then re-enters as a tail call, so the frame the body runs in
//! has the body's own layout.
//!
//! # Contents
//! - [`LazyCompileRequest`] / [`LazyCompileHook`] — the host compile.
//! - `Interpreter::compile_lazy_body` — compile (or take the body a code
//!   cache kept, [`crate::lazy_body_cache`]), link and forward one record.
//!
//! # Invariants
//! - A failed link preserves the resource error and leaves the record retryable.
//! - After publication every resolution of the record id
//!   reaches the compiled body (`ExecutionContext::for_function`).
//! - The interpreter publishes the body layout and any nested functions
//!   before the creator forwards its record. No old owner survives the switch.
//! - The body inherits its creator's directory and source registry. Its spans
//!   and [[SourceText]] ranges index the same text. Cached bodies retain
//!   parser literals, decoded once on the same path as fresh compilations.
//!
//! # See also
//! - `crate::code_space::CodeSpace::link_lazy_body`
//! - `crate::interp::call_dispatch` for the first-entry interception.

use otter_bytecode::{BytecodeModule, LazyCompileRequest};

use crate::{ExecutionContext, Interpreter, Value, VmError};

/// Host compile of one lazy body; `Err` carries the SyntaxError message.
pub type LazyCompileHook =
    std::sync::Arc<dyn Fn(LazyCompileRequest<'_>) -> Result<BytecodeModule, String> + Send + Sync>;

impl Interpreter {
    /// Install the compiler lazy records' bodies are compiled with.
    pub fn set_lazy_compile_hook(&mut self, hook: Option<LazyCompileHook>) {
        self.lazy_compile_hook = hook;
    }

    /// How many lazy records' bodies this isolate has compiled.
    #[must_use]
    pub fn lazy_bodies_compiled(&self) -> u64 {
        self.lazy_bodies_compiled
    }

    /// Compile the body of lazy record `function_id`, created over the
    /// context `closure_context`, link it and forward the record to it.
    ///
    /// # Errors
    /// A SyntaxError when the host cannot compile the body; a link failure
    /// as its VM error.
    pub(crate) fn compile_lazy_body(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        closure_context: Value,
    ) -> Result<(), VmError> {
        let hook = self
            .lazy_compile_hook
            .clone()
            .ok_or_else(|| self.err_syntax("lazy function body without a compiler".into()))?;
        let record = context
            .function(function_id)
            .ok_or(VmError::InvalidOperand)?;
        let chain = self.eval_caller_chain(context, closure_context)?;
        let module = context.linked_module();
        let url = if record.module_url.is_empty() {
            context.module_name()
        } else {
            record.module_url.as_str()
        };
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
        let resolutions = module.resolutions_for(url);
        let environment = module.lazy_environment_for(url);
        // A script the embedder caches keeps each first-call body, and a
        // body it kept on an earlier load answers this call.
        let kept = record
            .lazy
            .filter(|_| self.lazy_body_store.keeps(url))
            .map(|lazy| {
                let fingerprint =
                    crate::lazy_body_cache::fingerprint(&chain, environment, resolutions);
                (lazy.range, fingerprint)
            });
        let reused = kept.and_then(|(range, fingerprint)| {
            let bytes = self.lazy_body_store.find(url, range, fingerprint)?;
            crate::lazy_body_cache::decode(bytes, url)
        });
        let mut body = match reused {
            Some(body) => body,
            None => {
                let input = self
                    .resource_account
                    .reserve_compilation(source)
                    .map_err(|error| self.err_resource(error))?;
                let body = hook(LazyCompileRequest {
                    source,
                    module_url: url,
                    function: record,
                    chain: &chain,
                    environment,
                    resolutions,
                })
                .map_err(|message| self.err_syntax(message.into()))?;
                drop(input);
                if let Some((range, fingerprint)) = kept
                    && let Some(bytes) = crate::lazy_body_cache::encode(&body)
                {
                    self.lazy_body_store.record(
                        url,
                        crate::lazy_body_cache::LazyBody {
                            range,
                            fingerprint,
                            bytes,
                        },
                    );
                }
                self.lazy_bodies_compiled += 1;
                body
            }
        };
        if context.sources().is_escaped() {
            crate::eval_source::decode_module(&mut body);
        }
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
        context.set_lazy_forward(function_id, linked.function_base());
        self.owner_cache.get_mut().forget(function_id);
        Ok(())
    }
}
