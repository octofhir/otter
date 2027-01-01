//! Classic script, eval and lazy function compilation.
//!
//! # Contents
//! Classic and lazy compilation, eval-goal source names and CommonJS wrappers.
//!
//! # Invariants
//! Eval retains its caller context and source location. Fresh modules
//! are admitted before entering the VM. Cache hits keep their original proof.
//!
//! # See also
//! - [`crate::Runtime`] owns the runtime session.

use crate::lazy_body_cache::CodeCache;
use otter_bytecode::{EvalGoal, VerifiedBytecodeModule};
use otter_resource::CompileSource;
use otter_vm::{CompileFailure, CompileRequest};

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

/// How a file that is not an explicit module runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommonJsRouting {
    /// Inside the CommonJS module wrapper.
    CommonJs,
    /// As an ES module: the source parses as one.
    Module,
    /// As a classic script.
    Script,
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

/// Dispatch the requested source goal once. Only eval code can use the
/// host's eval cache. Embedded wrappers honor the configured compiler.
pub(super) fn source_compiler(
    compile_hook: Option<std::sync::Arc<dyn RuntimeCompileHook>>,
    code_cache: std::sync::Arc<CodeCache>,
) -> otter_vm::SourceCompiler {
    std::sync::Arc::new(move |request, account| {
        match request {
            CompileRequest::Lazy(input) => code_cache.lazy_body(input, account),
            CompileRequest::Embedded { unit, url } => {
                embedded_commonjs_module(unit, compile_hook.as_deref(), account)
                    .map(|module| module.with_module_url(url))
            }
            CompileRequest::CommonJsFile { source, url, kind } => {
                let kind = match kind {
                    otter_bytecode::SourceKind::TypeScript => SourceKind::TypeScript,
                    _ => SourceKind::JavaScript,
                };
                commonjs_file_module(source, url, kind, compile_hook.is_none(), account)
            }
            CompileRequest::Eval { input, goal } => {
                let source = input.text();
                // An unretained input only establishes syntax error precedence.
                let retained = matches!(input, CompileSource::Scoped { .. });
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
                if retained
                    && compile_hook.is_none()
                    && code_cache::eval_is_cacheable(source, goal)
                    && let Some(cache) = code_cache.hook()
                {
                    return code_cache::cached_eval(&code_cache, &*cache, source, goal, compile);
                }
                compile()
            }
        }
    })
}

/// A builtin CommonJS wrapper the product build compiled: the configured
/// compiler's output for its exact text when a compile hook is installed,
/// otherwise the embedded module admitted by the product build.
pub(super) fn embedded_commonjs_module(
    unit: &'static EmbeddedCommonJs,
    compile_hook: Option<&dyn RuntimeCompileHook>,
    account: &otter_resource::ResourceAccount,
) -> Result<VerifiedBytecodeModule, CompileFailure> {
    if let Some(hook) = compile_hook {
        let source = module_loader::ResolvedSource {
            url: unit.url.to_owned(),
            kind: SourceKind::JavaScript,
            jsx: None,
            text: otter_resource::SharedSource::from_static(unit.source),
        };
        let _lease = account
            .reserve_compilation(unit.source)
            .map_err(CompileFailure::Resource)?;
        let mut compiled = hook
            .compile(RuntimeCompileRequest { source: &source })
            .map_err(|error| CompileFailure::Syntax(error.to_string()))?;
        compiled.bytecode.mark_primordial_iteration();
        return VerifiedBytecodeModule::new(compiled.bytecode)
            .map_err(CompileFailure::InvalidBytecode);
    }
    // The build verified these exact bytes; they are part of the binary.
    otter_bytecode::binary::decode_build_artifact(unit.bytecode).map_err(|error| match error {
        otter_bytecode::binary::ModuleDecodeError::Verify(error) => {
            CompileFailure::InvalidBytecode(error)
        }
        error => CompileFailure::Syntax(format!(
            "invalid embedded bytecode for '{}': {error}",
            unit.url
        )),
    })
}

/// A file module's CommonJS wrapper: a compile kept from an earlier run of
/// the same text when the compile cache holds one, else a fresh compile that
/// is kept for the next run. Package code is loaded again on every launch, so
/// unlike one-off scripts its entries are read back.
fn commonjs_file_module(
    source: &str,
    url: &str,
    kind: SourceKind,
    use_cache: bool,
    account: &otter_resource::ResourceAccount,
) -> Result<VerifiedBytecodeModule, CompileFailure> {
    let cache = use_cache
        .then(compile_cache::CompileCache::user_default)
        .flatten();
    let key = cache
        .as_ref()
        .map(|_| compile_cache::cache_key(source, kind, "<commonjs>"));
    if let (Some(cache), Some(key)) = (&cache, &key)
        && let Some(verified) = cache.load(key, source)
    {
        return Ok(verified.with_module_url(url));
    }
    let _lease = account
        .reserve_compilation(source)
        .map_err(CompileFailure::Resource)?;
    let module = otter_compiler::compile_eval_source(
        CompileSource::Borrowed(source),
        kind,
        url,
        EvalGoal::CommonJs,
        compile_cache::COMMONJS_FUNCTIONS,
    )
    .map_err(compile_error)?;
    let module = VerifiedBytecodeModule::new(module).map_err(CompileFailure::InvalidBytecode)?;
    if let (Some(cache), Some(key)) = (&cache, &key) {
        cache.store(key, module.module());
    }
    Ok(module)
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
