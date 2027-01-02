//! Classic script, eval and lazy function compilation.
//!
//! # Contents
//! Classic scripts, eval, dynamic constructors and lazy body admission.
//!
//! # Invariants
//! Eval retains its caller context and source location. Fresh modules
//! are admitted before entering the VM. Cache hits keep their original proof.
//!
//! # See also
//! - [`crate::Runtime`] owns the runtime session.

use crate::lazy_body_cache::CodeCache;
use otter_bytecode::{EvalGoal, VerifiedBytecodeModule};
use otter_resource::{CompileSource, ResourceAccount, SharedSource, SourceCompileScope};
use otter_vm::{CompileFailure, CompiledSource, SourceCompiler};

use crate::*;

/// Render a compile failure as the message a JS `SyntaxError` carries. The
/// parser's own diagnostics are the message; the error type's `syntax:` prefix
/// belongs in host logs, not in `error.message`.
pub(crate) fn compile_error(error: otter_compiler::CompileError) -> CompileFailure {
    CompileFailure::Syntax(match error {
        otter_compiler::CompileError::Syntax { messages, .. } => messages.join("; "),
        other => other.to_string(),
    })
}

/// The default compiler's output for the classic script `source`: pure
/// work over the text, which any thread can do.
pub(crate) fn compile_classic_script(
    source: &SourceInput,
    specifier: &str,
    policy: otter_compiler::CompileOptions,
) -> Result<CompiledModule, OtterError> {
    if source.allow_top_level_await {
        // Embedder snippet APIs opt into module-grade top-level `await`
        // while staying on the classic-script pipeline.
        let bytecode =
            compile_script_source_with_top_level_await(&source.text, source.kind, specifier)
                .map_err(|err| map_compile_error(err, specifier))?;
        return CompiledModule::from_bytecode(bytecode)
            .map_err(|err| map_compile_error(err, specifier));
    }
    otter_compiler::compile_script_source_to_module_with_options(
        &source.text,
        source.kind,
        specifier,
        policy,
    )
    .map_err(|err| map_compile_error(err, specifier))
}

/// Share a single source owner between the parser and executing chunk.
/// Syntax diagnostics take precedence over retention failure.
fn compile_dynamic(
    text: String,
    account: &ResourceAccount,
    compile: impl FnOnce(CompileSource<'_>) -> Result<VerifiedBytecodeModule, CompileFailure>,
) -> Result<CompiledSource, CompileFailure> {
    let text = match SharedSource::try_admit(account, text) {
        Ok(text) => text,
        Err((text, error)) => {
            compile(CompileSource::Linked(&text))?;
            return Err(CompileFailure::Source(error));
        }
    };
    let escaped = otter_bytecode::wtf16::is_escaped(&text);
    let mut scope = SourceCompileScope::new(text);
    let module = compile(scope.input(escaped))?;
    Ok(CompiledSource {
        module,
        scope,
        prologue: 0,
        escaped,
    })
}

impl SourceCompiler for CodeCache {
    fn eval(
        &self,
        text: String,
        goal: EvalGoal<'_>,
        account: &ResourceAccount,
    ) -> Result<Option<CompiledSource>, CompileFailure> {
        if !matches!(goal, EvalGoal::Script) && is_native_syntax_hint(&text) {
            return Ok(None);
        }
        compile_dynamic(text, account, |input| {
            let source = input.text();
            let retained = match &input {
                CompileSource::Scoped { source, .. } => Some(*source),
                _ => None,
            };
            let compile = || {
                let _lease = account
                    .reserve_compilation(source)
                    .map_err(CompileFailure::Resource)?;
                let (url, policy) = match goal {
                    EvalGoal::Script => ("<evalScript>", otter_compiler::CompileOptions::Eager),
                    _ => (
                        source_url_comment(source).unwrap_or("<eval>"),
                        LAZY_FUNCTIONS,
                    ),
                };
                let module = otter_compiler::compile_eval_source(
                    input,
                    SourceKind::JavaScript,
                    url,
                    goal,
                    policy,
                )
                .map_err(compile_error)?;
                VerifiedBytecodeModule::new(module).map_err(CompileFailure::InvalidBytecode)
            };
            if let Some(owner) = retained
                && self.cache_eval
                && code_cache::eval_is_cacheable(source, goal)
                && let Some(cache) = self.hook()
            {
                return code_cache::cached_eval(self, &*cache, owner, goal, compile);
            }
            compile()
        })
        .map(Some)
    }

    fn function(
        &self,
        kind: otter_bytecode::DynamicFunctionKind,
        params: &str,
        body: &str,
        account: &ResourceAccount,
    ) -> Result<(CompiledSource, bool), CompileFailure> {
        let (text, end) = otter_compiler::dynamic_function_source(kind, params, body);
        // Lazy nested bodies can contain template sites absent from the
        // outer bytecode. Only share when no template can be present.
        let reusable = !text.contains('`');
        let compiled = compile_dynamic(text, account, |input| {
            let source = input.text();
            let _lease = account
                .reserve_compilation(source)
                .map_err(CompileFailure::Resource)?;
            let url = source_url_comment(source).unwrap_or("<eval>");
            let module = otter_compiler::compile_dynamic_function(input, end, url, LAZY_FUNCTIONS)
                .map_err(compile_error)?;
            VerifiedBytecodeModule::new(module).map_err(CompileFailure::InvalidBytecode)
        })?;
        Ok((compiled, reusable))
    }

    fn lazy(
        &self,
        input: otter_bytecode::LazyCompileRequest<'_>,
        account: &ResourceAccount,
    ) -> Result<VerifiedBytecodeModule, CompileFailure> {
        self.lazy_body(input, account)
    }
}

/// Existing harness compatibility is confined to the runtime's eval policy.
fn is_native_syntax_hint(source: &str) -> bool {
    let trimmed = source.trim();
    (trimmed.starts_with("%PrepareFunctionForOptimization(")
        || trimmed.starts_with("%OptimizeFunctionOnNextCall("))
        && trimmed.ends_with(')')
}

/// The name eval-goal code gives itself with a `//# sourceURL=` comment (or
/// the older `//@ sourceURL=`), the last one when there are several.
///
/// Bundlers and script loaders that run fetched text through `eval` name it
/// this way, so its functions are reported — in stacks and to a dynamic
/// `import()` resolving a relative specifier — as the file it came from rather
/// than as anonymous eval code. Only a name with no whitespace in it counts.
fn source_url_comment(source: &str) -> Option<&str> {
    const SUFFIX: &str = " sourceURL=";
    let bytes = source.as_bytes();
    let marker = memchr::memrchr2_iter(b'#', b'@', bytes).find(|&at| {
        bytes[..at].ends_with(b"//") && bytes[at + 1..].starts_with(SUFFIX.as_bytes())
    })?;
    let rest = &source[marker + 1 + SUFFIX.len()..];
    let end = rest
        .find(['\n', '\r', '\u{2028}', '\u{2029}'])
        .unwrap_or(rest.len());
    let name = rest[..end].trim();
    (!name.is_empty() && !name.contains(char::is_whitespace) && !name.contains(['"', '\'']))
        .then_some(name)
}
