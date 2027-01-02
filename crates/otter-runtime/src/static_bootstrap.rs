//! Compile and link trusted realm installers, class glue and extension bundles.
//!
//! # Contents
//! - `ExtensionJs` owns one source/code/defined-name bundle.
//! - `prepare` shares exact hook, verifier, source and link admission between
//!   default construction and additional-realm installation.
//!
//! # Invariants
//! Each extension is one script; separate extensions keep declaration order.
//! A configured compile hook receives the original complete source and wins
//! over embedded default bytecode. Every bytecode path verifies before linking,
//! and every linked body owns the actual source registry and active realm. The
//! static sources register as program-image text. A hook bypasses the shared
//! cache. Only the main realm retains a source map for diagnostics.
//!
//! # See also
//! - `crate::script_source` for immutable source admission.
//! - `otter_bytecode::binary` for the current bytecode codec.

use crate::compile_cache::{CompileCache, cache_key};
use crate::{DiagnosticCode, OtterError, RuntimeCompileRequest, RuntimeHooks};
use otter_bytecode::VerifiedBytecodeModule;
use otter_compiler::{CompileOptions, CompiledModuleMetadata};
use otter_resource::SharedSource;
use otter_syntax::SourceKind;
use otter_vm::{ExecutionContext, Interpreter};

/// One build-produced classic script attached to an extension.
///
/// The product build compiles `source` as one script and emits `bytecode` using
/// the current bounded codec. Both representations and the declared names
/// belong to this one static descriptor. Runtime hooks still compile `source`.
#[derive(Debug, Clone, Copy)]
pub struct ExtensionJs {
    /// Complete original source, including separators between constituent files.
    pub source: &'static str,
    /// Current-codec bytecode the product build emitted from that exact source
    /// and verified; it is decoded without repeating the verifier.
    pub bytecode: &'static [u8],
    /// Global names defined by the bundle, in declaration order.
    pub defines: &'static [&'static str],
}

/// A build artifact carries its own admission proof. Installer source uses
/// eager intrinsic iteration. Main-realm class glue uses classic script policy.
pub(super) enum Script<'a> {
    Bundle(ExtensionJs),
    Installer(crate::SourceInput),
    Class {
        source: &'static str,
        cache: Option<&'a CompileCache>,
        metadata_budget: usize,
    },
}

pub(super) fn prepare(
    interp: &mut Interpreter,
    hooks: &RuntimeHooks,
    script: Script<'_>,
    url: &str,
    main: Option<(&crate::RuntimeSourceMapTable, &std::cell::Cell<u64>)>,
) -> Result<ExecutionContext, OtterError> {
    let account = interp.resource_account();
    let hook = hooks.compile_hook();
    let mut budget = otter_compiler::MAX_COMPILED_METADATA_BYTES;
    let mut artifact = None;
    let class_glue = matches!(script, Script::Class { .. });
    let default_cache;
    let (text, kind, cache) = match script {
        Script::Bundle(bundle) => {
            artifact = Some(bundle.bytecode);
            (
                SharedSource::from_static(bundle.source),
                SourceKind::JavaScript,
                None,
            )
        }
        Script::Installer(source) => {
            let text = crate::module_loader::admit_source(&account, url, source.text)
                .map_err(crate::module_loader::LoaderError::into_otter_error)?;
            default_cache = hook.is_none().then(CompileCache::user_default).flatten();
            (text, source.kind, default_cache.as_ref())
        }
        Script::Class {
            source,
            cache,
            metadata_budget,
        } => {
            budget = metadata_budget;
            (
                SharedSource::from_static(source),
                SourceKind::JavaScript,
                cache,
            )
        }
    };
    let metadata = |module: &VerifiedBytecodeModule| {
        main.map(|_| {
            CompiledModuleMetadata::span_only_from_bytecode_with_budget(module.module(), budget)
        })
        .transpose()
    };
    let cache = cache
        .filter(|_| hook.is_none())
        .map(|cache| (cache, cache_key(&text, kind, url)));
    let (verified, spans) = if let Some(bytes) = artifact.filter(|_| hook.is_none()) {
        let mut module = otter_bytecode::binary::decode_build_artifact(bytes).map_err(|error| {
            OtterError::Internal {
                code: DiagnosticCode::GlobalClassBootstrap.as_str().to_owned(),
                message: format!("invalid static extension bytecode: {error}"),
            }
        })?;
        if module.module().module != url {
            module = module.with_module_url(url);
        }
        let spans = metadata(&module).map_err(|error| crate::map_compile_error(error, url))?;
        (module, spans)
    } else if let Some((cache, key)) = &cache
        && let Some(module) = cache.load(key)
        && let Ok(spans) = metadata(&module)
    {
        (module, spans)
    } else {
        let input = account.reserve_compilation(&text)?;
        if class_glue && let Some((_, counter)) = main {
            counter.set(counter.get() + 1);
        }
        let mut compiled = if let Some(hook) = hook {
            hook.compile(RuntimeCompileRequest {
                text: &text,
                url,
                kind,
            })?
        } else {
            let policy = if class_glue {
                crate::LAZY_FUNCTIONS
            } else {
                CompileOptions::Eager
            };
            otter_compiler::compile_script_source_to_module_with_options(&text, kind, url, policy)
                .map_err(|error| crate::map_compile_error(error, url))?
        };
        drop(input);
        let module = if class_glue {
            VerifiedBytecodeModule::for_script(compiled.bytecode, url)?
        } else {
            compiled.bytecode.mark_primordial_iteration();
            VerifiedBytecodeModule::new(compiled.bytecode)?
        };
        if let Some((cache, key)) = cache {
            cache.store(&key, module.module());
        }
        (module, Some(compiled.metadata))
    };
    let sources = otter_vm::source_registry::SourceRegistry::for_script(
        &verified, url, text, 0, false, &account,
    )?;
    let context = interp.link_verified_module(verified, sources)?;
    if let (Some((maps, _)), Some(spans)) = (main, spans) {
        maps.record_compiled_metadata(&spans);
    }
    Ok(context)
}

#[cfg(test)]
mod tests;
