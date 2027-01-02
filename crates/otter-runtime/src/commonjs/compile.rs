//! Compile and admit CommonJS expressions before entering the VM.
//!
//! # Contents
//! File compilation, disk cache lookup and embedded builtin admission.
//!
//! # Invariants
//! Source ranges and the first-line offset always refer to the same wrapper.
//! Only the default compiler can use the product bytes and disk cache.
//!
//! # See also
//! - [`super::run_builtin_cjs_shim`] invokes the rooted expression.

use super::EmbeddedCommonJs;
use crate::{
    RuntimeCompileHook, RuntimeCompileRequest, SourceKind, compile_cache,
    compile_hooks::compile_error, module_loader::ModuleLoader,
};
use otter_bytecode::VerifiedBytecodeModule;
use otter_resource::{CompileSource, SharedSource, SourceCompileScope};
use otter_vm::{CompileFailure, CompiledSource};

fn expression(module: VerifiedBytecodeModule, text: SharedSource) -> CompiledSource {
    CompiledSource {
        module,
        scope: SourceCompileScope::new(text),
        prologue: otter_compiler::commonjs::WRAPPER_PREFIX.len() as u32,
        escaped: false,
    }
}

pub(super) fn builtin(
    unit: &'static EmbeddedCommonJs,
    loader: &ModuleLoader,
) -> Result<CompiledSource, CompileFailure> {
    let module = embedded_commonjs_module(unit, loader.compile_hook(), loader.resource_account())?;
    Ok(expression(
        module.with_module_url(unit.url),
        SharedSource::from_static(unit.source),
    ))
}

pub(super) fn file(
    body: &str,
    url: &str,
    kind: Option<SourceKind>,
    loader: &ModuleLoader,
) -> Result<CompiledSource, CompileFailure> {
    let kind = match kind {
        Some(SourceKind::TypeScript) => SourceKind::TypeScript,
        _ => SourceKind::JavaScript,
    };
    let source = otter_compiler::commonjs::wrapper_source(body);
    let account = loader.resource_account();
    let module =
        commonjs_file_module(&source, url, kind, loader.compile_hook().is_none(), account)?;
    let text = SharedSource::admit(account, source).map_err(CompileFailure::Source)?;
    Ok(expression(module, text))
}

/// A builtin CommonJS wrapper the product build compiled: the configured
/// compiler's output for its exact text when a compile hook is installed,
/// otherwise the embedded module admitted by the product build.
fn embedded_commonjs_module(
    unit: &'static EmbeddedCommonJs,
    compile_hook: Option<&dyn RuntimeCompileHook>,
    account: &otter_resource::ResourceAccount,
) -> Result<VerifiedBytecodeModule, CompileFailure> {
    if let Some(hook) = compile_hook {
        let _lease = account
            .reserve_compilation(unit.source)
            .map_err(CompileFailure::Resource)?;
        let mut compiled = hook
            .compile(RuntimeCompileRequest {
                text: unit.source,
                url: unit.url,
                kind: SourceKind::JavaScript,
            })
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
        && let Some(verified) = cache.load(key)
    {
        return Ok(verified.with_module_url(url));
    }
    let _lease = account
        .reserve_compilation(source)
        .map_err(CompileFailure::Resource)?;
    let module = otter_compiler::compile_commonjs(
        CompileSource::Linked(source),
        kind,
        url,
        compile_cache::COMMONJS_FUNCTIONS,
    )
    .map_err(compile_error)?;
    let module = VerifiedBytecodeModule::new(module).map_err(CompileFailure::InvalidBytecode)?;
    if let (Some(cache), Some(key)) = (&cache, &key) {
        cache.store(key, module.module());
    }
    Ok(module)
}
