//! Code cache an embedder keeps beside a script it loads again.
//!
//! A browser loading a page it saw before has every script's bytes in its
//! disk cache. It can keep the compiled script beside them: the first run
//! hands back bytes, the next run takes them and skips parsing and
//! compiling. The bytes are this engine's to read; nobody else interprets
//! them.
//!
//! # Contents
//! - [`Runtime::run_script_cached`] — run a classic script from cached
//!   bytes when they still match, and produce fresh ones when they do not.
//! - [`PreparedScript`] / [`Runtime::run_prepared_script`] — the same in two
//!   steps: compile or decode on any thread, then run.
//! - [`Runtime::script_code_cache`] — the bytes again once the script's
//!   functions have run, with the bodies they compiled on their first call.
//! - [`Runtime::web_module_code_caches`] — the same for delivered web
//!   modules, whose bytes the module map reads back.
//! - [`Runtime::compile_script_cache`] — produce the bytes without running.
//!
//! # Invariants
//! - Bytes are a magic tag, the compile-cache key of the exact compile
//!   (compiler fingerprint, engine version, source text, kind), the module
//!   encoding without its source, and a section of function bodies compiled
//!   on a first call (`crate::lazy_body_cache`). A run uses them only when the
//!   key matches the source it is given, and only after the bytecode
//!   verifier accepts the decoded module; a body links through the verifier
//!   when its function is first called.
//! - A classic script's specifier is not part of the key: its compiled form
//!   names the specifier only in the URLs a run stamps, so the same bytes
//!   served from another address (a bundle whose query string changes every
//!   load) are the same compile.
//! - Anything that does not match — another engine build, an edited script,
//!   a damaged entry — is a miss: the script compiles as it would without a
//!   cache, and fresh bytes come back.
//! - A cached run is the run the same compile would give: function URLs are
//!   stamped with the specifier exactly as a fresh compile's are.
//! - The bytes hold the default compiler's output; a runtime with a compile
//!   hook neither uses nor produces them.
//!
//! # See also
//! - `crate::compile_cache` for the key and the engine's own disk cache.
//! - `crate::lazy_body_cache` for how first-call bodies are kept and used.

use crate::compile_cache::{CompileCacheKey, MAX_COMPILE_CACHE_ENTRY_BYTES, cache_key};
use crate::lazy_body_cache::{CodeCache, KeptScript};
use crate::{ExecutionResult, OtterError, Runtime, RuntimeCodeCacheHook, SourceInput};

/// First bytes of every code-cache entry.
const CODE_CACHE_MAGIC: &[u8; 8] = b"ottercc\0";

/// First bytes of every entry for text compiled by `eval`.
const EVAL_CACHE_MAGIC: &[u8; 8] = b"otterev\0";

/// Shortest `eval` text worth a cache entry: below it, compiling again
/// costs less than reading back.
const MIN_CACHED_EVAL_BYTES: usize = 16 * 1024;

impl Runtime {
    /// Run a classic script, compiling it only when `cache` does not hold
    /// its compiled form.
    ///
    /// `cache` is what an earlier call returned for the same script, or
    /// `None` the first time. Returns the run's result and, when the cache
    /// could not be used, fresh bytes to keep in its place.
    ///
    /// # Errors
    /// As [`Self::run_script`].
    pub fn run_script_cached(
        &mut self,
        source: SourceInput,
        specifier: &str,
        cache: Option<&[u8]>,
    ) -> Result<(ExecutionResult, Option<Vec<u8>>), OtterError> {
        // A compile hook is another compiler: its output is not what the
        // key names, so the cache neither serves nor records it.
        if self.config.hooks.compile_hook().is_some() {
            return self
                .run_script(source, specifier)
                .map(|result| (result, None));
        }
        self.run_prepared_script(PreparedScript::prepare_with_account(
            source,
            specifier,
            cache,
            &self.config.resource_account,
        ))
    }

    /// Run a script [`PreparedScript::prepare`] compiled or read back,
    /// possibly on another thread: the same run [`Self::run_script_cached`]
    /// gives, and the same fresh bytes.
    ///
    /// # Errors
    /// As [`Self::run_script`], the prepared script's syntax errors
    /// included.
    pub fn run_prepared_script(
        &mut self,
        prepared: PreparedScript,
    ) -> Result<(ExecutionResult, Option<Vec<u8>>), OtterError> {
        let PreparedScript {
            source,
            specifier,
            prepared,
        } = prepared;
        // A compile hook is another compiler, whose output the prepared
        // script is not.
        if self.config.hooks.compile_hook().is_some() {
            return self
                .run_script(source, &specifier)
                .map(|result| (result, None));
        }
        let specifier = specifier.as_str();
        self.interp.begin_jit_debug_capture();
        let (result, fresh) = self.with_direct_timeout(move |runtime| {
            let start = std::time::Instant::now();
            let Prepared {
                module,
                kept,
                metadata,
                fresh,
            } = prepared?;
            let bytes = fresh.then(|| {
                runtime
                    .scripts_compiled
                    .set(runtime.scripts_compiled.get() + 1);
                kept.encode()
            });
            let context = runtime.link_script(module, source, specifier, &metadata, Some(kept))?;
            runtime
                .run_linked_script_with_context_since(context, start)
                .map(|(result, _)| (result, bytes))
        })?;
        Ok((self.attach_jit_debug_report(result), fresh))
    }

    /// Compile a classic script into the bytes [`Self::run_script_cached`]
    /// runs it from, without running it.
    ///
    /// # Errors
    /// The script's syntax errors, or a module too large to encode.
    pub fn compile_script_cache(
        &self,
        source: &SourceInput,
        specifier: &str,
    ) -> Result<Vec<u8>, OtterError> {
        let compiled = self.compile_source(source, specifier)?;
        encode(&compiled.bytecode, &script_key(source), specifier)
            .map(|top| KeptScript::new(top).encode())
    }

    /// The bytes to keep for `specifier` in place of the ones
    /// [`Self::run_script_cached`] ran it from or returned, now that its
    /// functions have run: the same script, and every function body
    /// compiled on a first call since, so a later run compiles none of
    /// them. `None` when no body compiled since the script ran or since the
    /// last call, so the kept bytes are still the whole answer.
    pub fn script_code_cache(&mut self, specifier: &str) -> Option<Vec<u8>> {
        self.code_cache.updated(specifier)
    }

    /// The code caches to keep for delivered web modules (see
    /// [`crate::web_modules::WebModuleMap::produce_code_caches`]): each module compiled
    /// since the last call, and each module whose functions compiled a
    /// body on a first call since, with every body it kept.
    pub fn web_module_code_caches(&mut self) -> Vec<crate::web_modules::WebModuleCodeCache> {
        let Some(map) = self.web_module_map().cloned() else {
            return Vec::new();
        };
        let mut caches = map.take_code_caches();
        for (compiled_as, request_url) in map.kept_urls() {
            if let Some(bytes) = self.code_cache.updated(&compiled_as) {
                caches.retain(|cache| cache.request_url != request_url);
                caches.push(crate::web_modules::WebModuleCodeCache { request_url, bytes });
            }
        }
        caches
    }

    /// Keep the compiled form of large `eval` text in `hook`, and
    /// read it back from there: a page that evaluates the same library on
    /// every load (a script fetched and handed to `eval`) compiles it once.
    pub fn set_code_cache_hook(&self, hook: Option<std::sync::Arc<dyn RuntimeCodeCacheHook>>) {
        self.code_cache.set_hook(hook);
    }

    /// Store again, through the code-cache hook, each cached `eval` whose
    /// functions compiled a body on a first call since it ran or since the
    /// last call, with every body it kept.
    pub fn keep_eval_code_caches(&mut self) {
        let Some(hook) = self.code_cache.hook() else {
            return;
        };
        for (key, bytes) in self.code_cache.updated_evals() {
            hook.store(&key, bytes);
        }
    }

    /// Associate each accepted web fragment with the text its functions use.
    pub(crate) fn adopt_web_module_bodies(&self, linked: &mut crate::module_graph::LinkedProgram) {
        for (url, kept) in linked.kept.drain(..) {
            if let Some(text) = linked.module_sources.get(&url) {
                self.code_cache.keep(&url, text, kept);
            }
        }
    }
}

/// The key of a classic script's compile: its text and kind, under no
/// specifier, which a run stamps on the decoded functions instead.
fn script_key(source: &SourceInput) -> CompileCacheKey {
    cache_key(&source.text, source.kind, "")
}

/// A classic script compiled, or read back from its code-cache bytes, by
/// [`Self::prepare`] on any thread, for [`Runtime::run_prepared_script`]
/// to run on the isolate's.
///
/// A browser has a script's bytes before it runs the script: preparing it
/// as they arrive takes the parse and compile (or the decode and verify)
/// off the thread that runs the page.
pub struct PreparedScript {
    source: SourceInput,
    specifier: String,
    prepared: Result<Prepared, OtterError>,
}

struct Prepared {
    module: otter_bytecode::VerifiedBytecodeModule,
    kept: KeptScript,
    metadata: otter_compiler::CompiledModuleMetadata,
    /// Only fresh work contributes to compilation metrics and writeback.
    fresh: bool,
}

const _: fn() = || {
    fn send<T: Send>() {}
    send::<PreparedScript>();
};

impl PreparedScript {
    /// Compile `source`, run as `specifier`, unless `cache` holds its
    /// compiled form, which is then decoded and verified instead.
    #[must_use]
    pub fn prepare(source: SourceInput, specifier: &str, cache: Option<&[u8]>) -> Self {
        Self::prepare_inner(source, specifier, cache, None)
    }

    /// Prepare off-thread under the host's concurrent compiler input limit.
    /// A verified cache hit needs no compilation lease.
    #[must_use]
    pub fn prepare_with_account(
        source: SourceInput,
        specifier: &str,
        cache: Option<&[u8]>,
        account: &otter_resource::ResourceAccount,
    ) -> Self {
        Self::prepare_inner(source, specifier, cache, Some(account))
    }

    fn prepare_inner(
        source: SourceInput,
        specifier: &str,
        cache: Option<&[u8]>,
        account: Option<&otter_resource::ResourceAccount>,
    ) -> Self {
        let key = script_key(&source);
        let cached = cache.and_then(|bytes| {
            let (module, kept) = decode(CODE_CACHE_MAGIC, bytes, &key)?;
            let module = module.with_module_url(specifier);
            let metadata =
                otter_compiler::CompiledModuleMetadata::span_only_from_bytecode(module.module())
                    .ok()?;
            Some(Prepared {
                module,
                kept,
                metadata,
                fresh: false,
            })
        });
        let prepared = match cached {
            Some(hit) => Ok(hit),
            None => account
                .map(|account| account.reserve_compilation(&source.text))
                .transpose()
                .map_err(OtterError::from)
                .and_then(|_input| {
                    crate::compile_classic_script(&source, specifier, crate::LAZY_FUNCTIONS)
                })
                .and_then(|compiled| {
                    let module = otter_bytecode::VerifiedBytecodeModule::for_script(
                        compiled.bytecode,
                        specifier,
                    )?;
                    let top = encode(module.module(), &key, specifier)?;
                    Ok(Prepared {
                        module,
                        kept: KeptScript::new(top),
                        metadata: compiled.metadata,
                        fresh: true,
                    })
                }),
        };
        Self {
            source,
            specifier: specifier.to_owned(),
            prepared,
        }
    }

    /// The specifier the script runs as.
    #[must_use]
    pub fn specifier(&self) -> &str {
        &self.specifier
    }
}

/// Only substantial direct or indirect evals may keep lazy bodies.
pub(crate) fn eval_is_cacheable(source: &str, goal: otter_bytecode::EvalGoal<'_>) -> bool {
    use otter_bytecode::EvalGoal;
    source.len() >= MIN_CACHED_EVAL_BYTES
        && matches!(goal, EvalGoal::Direct { .. } | EvalGoal::Indirect)
}

fn eval_key(source: &str, goal: otter_bytecode::EvalGoal<'_>) -> CompileCacheKey {
    let specifier = match goal {
        otter_bytecode::EvalGoal::Direct {
            caller,
            strict,
            flags,
        } => format!(
            "<eval:{}:{}:{:016x}>",
            strict,
            flags.bits(),
            caller.fingerprint()
        ),
        _ => "<eval:indirect>".to_owned(),
    };
    cache_key(source, crate::SourceKind::JavaScript, &specifier)
}

/// The hook key of an eval entry whose bytes besides the bodies are `top`.
pub(crate) fn eval_entry_key(top: &[u8]) -> Option<&str> {
    let rest = top.strip_prefix(EVAL_CACHE_MAGIC.as_slice())?;
    let key = rest.get(..CompileCacheKey::LEN)?;
    std::str::from_utf8(key).ok()
}

/// An `eval` of `source`, read back from `hook` when it holds this
/// compile, compiled by `compile` and stored there when it does not. Either
/// way the runtime keeps the bodies its functions compile on a first
/// call, for [`Runtime::keep_eval_code_caches`].
pub(crate) fn cached_eval(
    cache: &CodeCache,
    hook: &dyn RuntimeCodeCacheHook,
    source: &otter_resource::SharedSource,
    goal: otter_bytecode::EvalGoal<'_>,
    compile: impl FnOnce() -> Result<otter_bytecode::VerifiedBytecodeModule, otter_vm::CompileFailure>,
) -> Result<otter_bytecode::VerifiedBytecodeModule, otter_vm::CompileFailure> {
    let key = eval_key(source, goal);
    if let Some(bytes) = hook.load(key.as_str())
        && let Some((module, kept)) = decode(EVAL_CACHE_MAGIC, &bytes, &key)
    {
        cache.keep(&module.module().module, source, kept);
        return Ok(module);
    }
    let module = compile()?;
    if let Ok(top) = encode_with(EVAL_CACHE_MAGIC, module.module(), &key, "<eval>") {
        let kept = KeptScript::new(top);
        hook.store(key.as_str(), kept.encode());
        cache.keep(&module.module().module, source, kept);
    }
    Ok(module)
}

/// Code-cache bytes of a fresh compile under `key`, without the body
/// section [`KeptScript::encode`] appends.
fn encode(
    module: &otter_bytecode::BytecodeModule,
    key: &CompileCacheKey,
    specifier: &str,
) -> Result<Vec<u8>, OtterError> {
    encode_with(CODE_CACHE_MAGIC, module, key, specifier)
}

/// [`encode`] under the entry tag `magic`.
fn encode_with(
    magic: &[u8; 8],
    module: &otter_bytecode::BytecodeModule,
    key: &CompileCacheKey,
    specifier: &str,
) -> Result<Vec<u8>, OtterError> {
    let encoded =
        otter_bytecode::binary::encode_module_bounded(module, MAX_COMPILE_CACHE_ENTRY_BYTES)
            .map_err(|error| OtterError::Internal {
                code: crate::DiagnosticCode::CompileUnknown.as_str().to_string(),
                message: format!("{specifier}: the compiled script cannot be cached: {error:?}"),
            })?;
    let length = u32::try_from(encoded.len()).map_err(|_| OtterError::Internal {
        code: crate::DiagnosticCode::CompileUnknown.as_str().to_string(),
        message: format!("{specifier}: the compiled script is too large to cache"),
    })?;
    let mut bytes = Vec::with_capacity(magic.len() + key.as_str().len() + 4 + encoded.len());
    bytes.extend_from_slice(magic);
    bytes.extend_from_slice(key.as_str().as_bytes());
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&encoded);
    Ok(bytes)
}

/// The module and bodies `bytes` hold for exactly this compile, if they
/// hold them.
fn decode(
    magic: &[u8; 8],
    bytes: &[u8],
    key: &CompileCacheKey,
) -> Option<(otter_bytecode::VerifiedBytecodeModule, KeptScript)> {
    let mut rest = bytes.strip_prefix(magic.as_slice())?;
    rest = rest.strip_prefix(key.as_str().as_bytes())?;
    let length = take_u32(&mut rest)? as usize;
    let module = rest.get(..length)?;
    rest = &rest[length..];
    let kept = KeptScript::decode(&bytes[..bytes.len() - rest.len()], rest)?;
    let module = otter_bytecode::binary::decode_module(module).ok()?;
    Some((module, kept))
}

pub(crate) fn take_u32(rest: &mut &[u8]) -> Option<u32> {
    let value = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?);
    *rest = &rest[4..];
    Some(value)
}
