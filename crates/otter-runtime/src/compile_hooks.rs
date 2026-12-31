//! Classic script, eval and lazy function compilation.
//!
//! # Contents
//! Classic and lazy compilation, eval-goal source names and CommonJS wrappers.
//!
//! # Invariants
//! Eval retains its caller context and source location.
//!
//! # See also
//! - [`crate::Runtime`] owns the runtime session.

use otter_bytecode::EvalGoal;
use otter_resource::CompileSource;

use crate::*;

/// Render a compile failure as the message a JS `SyntaxError` carries. The
/// parser's own diagnostics are the message; the error type's `syntax:` prefix
/// belongs in host logs, not in `error.message`.
pub(super) fn compile_error_message(error: otter_compiler::CompileError) -> String {
    match error {
        otter_compiler::CompileError::Syntax { messages, .. } => messages.join("; "),
        other => other.to_string(),
    }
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
pub(super) fn standard_eval_hook(
    compile_hook: Option<std::sync::Arc<dyn RuntimeCompileHook>>,
    code_cache: hooks::CodeCacheSlot,
) -> otter_vm::EvalHook {
    std::sync::Arc::new(move |input, options| {
        let source = input.text();
        let module = match options {
            EvalCompileOptions::Embedded(unit) => {
                return embedded_commonjs_module(unit, compile_hook.as_deref());
            }
            EvalCompileOptions::CommonJsFile { url, kind } => {
                let kind = match kind {
                    otter_bytecode::SourceKind::TypeScript => SourceKind::TypeScript,
                    _ => SourceKind::JavaScript,
                };
                return commonjs_file_module(source, url, kind, compile_hook.is_none());
            }
            EvalCompileOptions::Script => otter_compiler::compile_script_source(
                source,
                SourceKind::JavaScript,
                "<evalScript>",
            )
            .map_err(compile_error_message)?,
            EvalCompileOptions::Eval(goal) => {
                let compile = || {
                    otter_compiler::compile_eval_source(
                        input,
                        SourceKind::JavaScript,
                        source_url_comment(source).unwrap_or("<eval>"),
                        goal,
                        LAZY_FUNCTIONS,
                    )
                    .map_err(compile_error_message)
                };
                if compile_hook.is_none()
                    && code_cache::eval_is_cacheable(source, goal)
                    && let Some(cache) = code_cache.get()
                {
                    return code_cache::cached_eval(&*cache, source, goal, compile);
                }
                compile()?
            }
        };
        Ok(otter_vm::CompiledEvalSource::Fresh(module))
    })
}

/// A builtin CommonJS wrapper the product build compiled: the configured
/// compiler's output for its exact text when a compile hook is installed,
/// otherwise the embedded module after full verification.
pub(super) fn embedded_commonjs_module(
    unit: &'static EmbeddedCommonJs,
    compile_hook: Option<&dyn RuntimeCompileHook>,
) -> Result<otter_vm::CompiledEvalSource, String> {
    if let Some(hook) = compile_hook {
        let source = module_loader::ResolvedSource {
            url: unit.url.to_owned(),
            kind: SourceKind::JavaScript,
            jsx: None,
            text: otter_resource::SharedSource::from_static(unit.source),
        };
        return hook
            .compile(RuntimeCompileRequest { source: &source })
            .map(|mut compiled| {
                compiled.bytecode.mark_primordial_iteration();
                otter_vm::CompiledEvalSource::Fresh(compiled.bytecode)
            })
            .map_err(|error| error.to_string());
    }
    // The build verified these exact bytes; they are part of the binary.
    otter_bytecode::binary::decode_build_artifact(unit.bytecode)
        .map(otter_vm::CompiledEvalSource::Verified)
        .map_err(|error| format!("invalid embedded bytecode for '{}': {error}", unit.url))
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
) -> Result<otter_vm::CompiledEvalSource, String> {
    let cache = use_cache
        .then(compile_cache::CompileCache::user_default)
        .flatten();
    let key = cache
        .as_ref()
        .map(|_| compile_cache::cache_key(source, kind, "<commonjs>"));
    if let (Some(cache), Some(key)) = (&cache, &key)
        && let Some(verified) = cache.load(key, source)
    {
        return Ok(otter_vm::CompiledEvalSource::Verified(verified));
    }
    let module = otter_compiler::compile_eval_source(
        CompileSource::Borrowed(source),
        kind,
        url,
        EvalGoal::CommonJs,
        compile_cache::COMMONJS_FUNCTIONS,
    )
    .map_err(compile_error_message)?;
    if let (Some(cache), Some(key)) = (&cache, &key) {
        cache.store(key, &module);
    }
    Ok(otter_vm::CompiledEvalSource::Fresh(module))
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

/// The compiler of lazily compiled function bodies.
pub(crate) fn lazy_compile_hook() -> otter_vm::LazyCompileHook {
    std::sync::Arc::new(|input| {
        otter_compiler::compile_lazy_function(input).map_err(compile_error_message)
    })
}
