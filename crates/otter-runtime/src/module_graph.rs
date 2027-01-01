//! Build and link source modules into one executable graph.
//!
//! The compiler collects source facts once. The loader resolves its requests
//! and the same imports drive prefetch, cache validation and code generation.
//! The runtime freezes resolved dependencies and exports. The compiler
//! consumes that graph in static post-order and emits the entry driver.
//! The VM owns dependency evaluation, cycles and per-module await gates.
//!
//! # Contents
//! - [`load_program`] — load + link a graph rooted at a file path.
//! - [`load_program_source`] — load + link a graph whose entry source and URL
//!   were already supplied by an embedder.
//! - `ModuleGraphBuilder -> LinkedProgram` — transient graph
//!   discovery followed by frozen linked output.
//! - [`GraphError`] — distinct error enum for graph-build failures.
//!
//! # Invariants
//! - Module URLs are canonical absolute URLs supplied by the loader or
//!   embedder (`file:`, `http:`, `https:`, or a registered host scheme).
//! - Each module is parsed and compiled at most once per run. An unchanged
//!   source whose requests still resolve to the targets it was compiled
//!   against is taken from the compile cache with no parse at all; a CommonJS
//!   file's export list is cached by its source the same way.
//! - Literal dynamic-import target failures are deferred into a synthetic
//!   module init so the eventual `import()` rejects instead of failing the
//!   entry graph; one whose specifier does not resolve is left to the call,
//!   which resolves it when it runs and rejects then, with Node's error when
//!   Node has one ([`LoaderError::node_error`]).
//! - Linking is deterministic — modules visit in the order their
//!   imports first appear so the merged function table reflects
//!   source-graph topology.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-cyclic-module-records>
//! - `otter_vm::Interpreter::evaluate_module` drives the linked graph.

mod exports;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

pub use exports::LinkedExports;
use indexmap::IndexMap;
use otter_bytecode::{BytecodeModule, BytecodeRebaseError};
use otter_compiler::{
    CompileError, CompiledImport, CompiledImportKind, CompiledModule, CompiledModuleMetadata,
    ImportRequest, ModuleHostInfo, analyze_module, compile_module_program,
};
use otter_syntax::{SourceKind, SyntaxError, with_program};
use oxc_ast::ast::Program;

use crate::module_loader::{LoaderError, ModuleLoader};

/// Opt-in phase timings for one module-graph load and execution.
///
/// Graph construction fills resolve, load, parse, compile, and link. The
/// runtime adds module instantiation to link time and records execute time.
/// Every value is cumulative across all modules in the graph.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModulePhaseTimings {
    /// Canonical specifier resolution time.
    pub resolve_time_ns: u64,
    /// Source read/fetch time.
    pub load_time_ns: u64,
    /// OXC parse time.
    pub parse_time_ns: u64,
    /// Bytecode lowering and CodeBlock construction time.
    pub compile_time_ns: u64,
    /// Graph validation, merge, and runtime instantiation time.
    pub link_time_ns: u64,
    /// Interpreter/JIT execution and microtask-drain time.
    pub execute_time_ns: u64,
}

fn duration_ns(duration: Duration) -> u64 {
    duration.as_nanos().min(u128::from(u64::MAX)) as u64
}

/// Error variants for [`load_program`].
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum GraphError {
    /// Cooperative graph preparation cancellation.
    #[error("module graph preparation interrupted")]
    Interrupted,
    /// Loader-side failure (resolve / load / extension).
    #[error("{0}")]
    Loader(#[from] LoaderError),
    /// Parse failed for a module.
    #[error("parse failed for `{url}`: {error}")]
    Parse {
        /// Module URL.
        url: String,
        /// Structured parser error.
        error: SyntaxError,
    },
    /// A compiled fragment could not be placed in the linked bytecode tables.
    #[error("cannot link bytecode: {0}")]
    Link(BytecodeRebaseError),
    /// The merged graph failed structural bytecode admission.
    #[error("invalid linked bytecode: {0}")]
    InvalidBytecode(String),
    /// Compiler rejected the module fragment.
    #[error("compile failed for `{url}`: {error}")]
    Compile {
        /// Module URL.
        url: String,
        /// Structured compiler error.
        error: CompileError,
    },
    /// §16.2.1.6 ResolveExport failure: a named import or named
    /// re-export references a binding the target module does not
    /// unambiguously export. Surfaces as a resolution-phase
    /// `SyntaxError`.
    #[error("SyntaxError: {message}")]
    Resolution {
        /// URL of the module whose import/re-export failed to resolve.
        url: String,
        /// Human-readable description of the unresolved binding.
        message: String,
    },
}

struct PendingSource {
    kind: SourceKind,
    text: otter_resource::SharedSource,
}

/// One module's requests resolved against the current loader.
struct ResolvedRequests {
    /// Existing compiled targets still agree with this loader.
    unchanged: bool,
    /// The import map the module compiles against.
    imports: HashMap<ImportRequest, String>,
    queued: IndexMap<String, (PendingSource, bool)>,
}

/// Disk and web entries share a single unlinked module payload. Spans,
/// source identity and source kind are already present in the bytecode.
fn encode_cached_module(compiled: &CompiledModule, prefix: &[&[u8]]) -> Option<Vec<u8>> {
    let metadata = &compiled.metadata;
    let aux = serde_json::to_vec(&(
        &metadata.imports,
        &metadata.exports,
        &metadata.named_imports,
    ))
    .ok()?;
    let limit = crate::compile_cache::MAX_COMPILE_CACHE_ENTRY_BYTES;
    let overhead = prefix.iter().map(|part| part.len()).sum::<usize>() + 8 + aux.len();
    let module = otter_bytecode::binary::encode_module_bounded(
        &compiled.bytecode,
        limit.checked_sub(overhead)?,
    )
    .ok()?;
    let mut bytes = Vec::with_capacity(overhead + module.len());
    for part in prefix {
        bytes.extend_from_slice(part);
    }
    for part in [&aux, &module] {
        bytes.extend_from_slice(&u32::try_from(part.len()).ok()?.to_le_bytes());
        bytes.extend_from_slice(part);
    }
    Some(bytes)
}

fn decode_cached_module<'a>(mut bytes: &'a [u8], url: &str) -> Option<(CompiledModule, &'a [u8])> {
    let aux_len = crate::code_cache::take_u32(&mut bytes)? as usize;
    let (aux, mut rest) = bytes.split_at_checked(aux_len)?;
    let module_len = crate::code_cache::take_u32(&mut rest)? as usize;
    let (module, rest) = rest.split_at_checked(module_len)?;
    if bytes.len() - rest.len() + 4 > crate::compile_cache::MAX_COMPILE_CACHE_ENTRY_BYTES {
        return None;
    }
    let bytecode = otter_bytecode::binary::decode_fragment(module, url)?;
    let mut compiled = CompiledModule::from_bytecode(bytecode).ok()?;
    let metadata = &mut compiled.metadata;
    (metadata.imports, metadata.exports, metadata.named_imports) =
        serde_json::from_slice(aux).ok()?;

    // Verify the two sections agree before using the requests for prefetch.
    let mut edges = match compiled.bytecode.module_resolutions.as_slice() {
        [] => [].iter(),
        [group] if group.referrer == url => group.edges.iter(),
        _ => return None,
    };
    for request in &metadata.imports {
        let dynamic = request.kind == CompiledImportKind::DynamicLiteral;
        let Some(target) = &request.target else {
            if dynamic {
                continue;
            }
            return None;
        };
        let edge = edges.next()?;
        if edge.specifier != request.specifier
            || edge.attr_type != request.attr_type
            || edge.target != *target
            || edge.kind != request.kind.request_kind()
        {
            return None;
        }
    }
    edges.next().is_none().then_some((compiled, rest))
}

/// Owns the scheduling queues, fragments and source handles until they
/// move directly into one linked program.
pub(super) struct ModuleGraphBuilder<'a> {
    loader: &'a ModuleLoader,
    entry_url: String,
    nodes: BTreeMap<String, CompiledModule>,
    kept: Vec<(String, crate::lazy_body_cache::KeptScript)>,
    /// Static reachability takes priority over speculative literal imports.
    required: IndexMap<String, PendingSource>,
    preloads: IndexMap<String, PendingSource>,
    module_sources: BTreeMap<String, otter_resource::SharedSource>,
    timings: Option<ModulePhaseTimings>,
    interrupt: Option<otter_vm::InterruptFlag>,
    /// Whether the entry is the program the caller asked to run, rather than a
    /// module some other code imported.
    entry_is_program: bool,
    /// Compiled modules and CommonJS export lists from earlier runs.
    cache: Option<crate::compile_cache::CompileCache>,
}

impl<'a> ModuleGraphBuilder<'a> {
    fn new(
        loader: &'a ModuleLoader,
        entry_url: String,
        entry_kind: SourceKind,
        entry_text: otter_resource::SharedSource,
    ) -> Self {
        let mut graph = Self::empty(loader, entry_url.clone());
        graph.required.insert(
            entry_url,
            PendingSource {
                kind: entry_kind,
                text: entry_text,
            },
        );
        graph
    }

    fn empty(loader: &'a ModuleLoader, entry_url: String) -> Self {
        Self {
            loader,
            entry_url,
            nodes: BTreeMap::new(),
            kept: Vec::new(),
            required: IndexMap::new(),
            preloads: IndexMap::new(),
            module_sources: BTreeMap::new(),
            timings: None,
            interrupt: None,
            entry_is_program: true,
            // A page's modules are not written to the user's compile cache:
            // what a person browsed must not outlive the page on disk.
            cache: if loader.web_modules().is_some() {
                None
            } else {
                crate::compile_cache::CompileCache::user_default()
            },
        }
    }

    /// The router already holds the parse and input lease for this file.
    /// Release both before processing dependencies or moving the source.
    pub(super) fn parsed_entry(
        loader: &'a ModuleLoader,
        path: &Path,
        kind: SourceKind,
        program: &Program<'_>,
        interrupt: otter_vm::InterruptFlag,
    ) -> Result<Self, GraphError> {
        let url = file_entry_url(path)?;
        let mut graph = Self::empty(loader, url.clone());
        graph.interrupt = Some(interrupt);
        graph.check_interrupted()?;
        graph.compile_fragment(&url, kind, program.source_text, false, Some(program))?;
        Ok(graph)
    }

    pub(super) fn finish_file(mut self, text: String) -> Result<LinkedProgram, GraphError> {
        let source = crate::module_loader::admit_source(
            self.loader.resource_account(),
            &self.entry_url,
            text,
        )?;
        self.module_sources.insert(self.entry_url.clone(), source);
        self.build_with_timings().map(|(linked, _)| linked)
    }

    fn check_interrupted(&self) -> Result<(), GraphError> {
        if self
            .interrupt
            .as_ref()
            .is_some_and(otter_vm::InterruptFlag::is_set)
        {
            Err(GraphError::Interrupted)
        } else {
            Ok(())
        }
    }

    fn add_resolve_time(&mut self, elapsed: Duration) {
        if let Some(timings) = &mut self.timings {
            timings.resolve_time_ns = timings.resolve_time_ns.saturating_add(duration_ns(elapsed));
        }
    }

    fn add_load_time(&mut self, elapsed: Duration) {
        if let Some(timings) = &mut self.timings {
            timings.load_time_ns = timings.load_time_ns.saturating_add(duration_ns(elapsed));
        }
    }

    fn add_parse_time(&mut self, elapsed: Duration) {
        if let Some(timings) = &mut self.timings {
            timings.parse_time_ns = timings.parse_time_ns.saturating_add(duration_ns(elapsed));
        }
    }

    fn add_compile_time(&mut self, elapsed: Duration) {
        if let Some(timings) = &mut self.timings {
            timings.compile_time_ns = timings.compile_time_ns.saturating_add(duration_ns(elapsed));
        }
    }

    fn resolve(&mut self, specifier: &str, referrer: Option<&str>) -> Result<String, LoaderError> {
        if self.timings.is_none() {
            return self.loader.resolve(specifier, referrer);
        }
        let started = Instant::now();
        let result = self.loader.resolve(specifier, referrer);
        self.add_resolve_time(started.elapsed());
        result
    }

    fn load_resolved(
        &mut self,
        url: String,
    ) -> Result<crate::module_loader::ResolvedSource, LoaderError> {
        if self.timings.is_none() {
            return self.loader.load_resolved(url);
        }
        let started = Instant::now();
        let result = self.loader.load_resolved(url);
        self.add_load_time(started.elapsed());
        result
    }

    /// Read a data file's bytes, whose encoding is the format's business
    /// rather than the loader's.
    fn read_data_file(&mut self, url: &str) -> Result<Vec<u8>, LoaderError> {
        if crate::module_loader::is_http_url(url) || self.loader.web_modules().is_some() {
            return self
                .loader
                .load_resolved(url.to_string())
                .map(|source| source.text.as_bytes().to_vec());
        }
        let path = url.strip_prefix("file://").unwrap_or(url);
        let started = Instant::now();
        let result = std::fs::read(path).map_err(|error| LoaderError::Load {
            url: url.to_string(),
            message: error.to_string(),
        });
        if self.timings.is_some() {
            self.add_load_time(started.elapsed());
        }
        result
    }

    fn build_with_timings(
        mut self,
    ) -> Result<(LinkedProgram, Option<ModulePhaseTimings>), GraphError> {
        while let Some(((url, source), dynamic)) = self
            .required
            .pop()
            .map(|entry| (entry, false))
            .or_else(|| self.preloads.pop().map(|entry| (entry, true)))
        {
            self.check_interrupted()?;
            let url_for_error = url.clone();
            if let Err(err) = self.load_one(url, source.kind, source.text, dynamic) {
                // Account exhaustion must reach the host even for a speculative
                // import. A JS failure stub would turn it into a catchable error.
                if dynamic && !matches!(err, GraphError::Loader(LoaderError::Resource { .. })) {
                    self.insert_dynamic_failure_node(url_for_error, &err)?;
                    continue;
                }
                return Err(err);
            }
        }
        let link_started = self.timings.is_some().then(Instant::now);
        let resolved_exports = exports::link(&self.nodes)?;
        let (module, metadata) = otter_compiler::link_modules(&self.entry_url, self.nodes)?;
        let module = otter_bytecode::VerifiedBytecodeModule::new(module)
            .map_err(|error| GraphError::InvalidBytecode(error.to_string()))?;
        if let (Some(timings), Some(started)) = (&mut self.timings, link_started) {
            timings.link_time_ns = duration_ns(started.elapsed());
        }
        Ok((
            LinkedProgram {
                module,
                metadata,
                resolved_exports,
                entry_url: self.entry_url,
                module_sources: self.module_sources,
                kept: self.kept,
            },
            self.timings,
        ))
    }

    fn load_one(
        &mut self,
        url: String,
        kind: SourceKind,
        text: otter_resource::SharedSource,
        optional_dynamic: bool,
    ) -> Result<(), GraphError> {
        debug_assert!(!self.nodes.contains_key(&url));
        if self.loader.is_hosted_url(&url) {
            let module = CompiledModule::hosted(&url);
            self.nodes.insert(url, module);
            return Ok(());
        }
        // Only untyped file dependencies need syntax detection. A module
        // can have no exports, and import() is also valid in CommonJS.
        let explicit_module = (self.entry_is_program && url == self.entry_url)
            || self.loader.web_modules().is_some()
            || crate::module_loader::is_data_url(&url)
            || url.ends_with(".mjs")
            || url.ends_with(".mts")
            || crate::url_to_path(&url).is_some_and(|path| {
                self.loader.package_type_for_path(&path)
                    == Some(crate::module_loader::LoaderPackageType::Module)
            });
        if explicit_module {
            self.compile_fragment(&url, kind, &text, optional_dynamic, None)?;
            self.module_sources.insert(url, text);
            return Ok(());
        }

        let key = self
            .cache
            .as_ref()
            .map(|_| crate::compile_cache::cache_key(&text, kind, "<commonjs-exports>"));
        let cached = self
            .cache
            .as_ref()
            .zip(key.as_ref())
            .and_then(|(cache, key)| {
                let bytes = cache.load_bytes(key)?;
                serde_json::from_slice::<Option<Vec<String>>>(&bytes).ok()
            });
        let names = match cached {
            Some(names) => {
                if names.is_none() {
                    self.compile_fragment(&url, kind, &text, optional_dynamic, None)?;
                }
                names
            }
            None => {
                let (names, elapsed) = parse_module(
                    self.loader,
                    &url,
                    kind,
                    &text,
                    self.timings.is_some(),
                    |program, is_module| {
                        if is_module {
                            self.compile_fragment(
                                &url,
                                kind,
                                &text,
                                optional_dynamic,
                                Some(program),
                            )?;
                            Ok(None)
                        } else {
                            Ok(Some(commonjs_export_names(program)))
                        }
                    },
                )?;
                self.add_parse_time(elapsed);
                if let Some((cache, key)) = self.cache.as_ref().zip(key.as_ref())
                    && let Ok(bytes) = serde_json::to_vec(&names)
                {
                    cache.store_bytes(key, &bytes);
                }
                names
            }
        };

        let text = if let Some(names) = names {
            // Only the shim has new syntax to parse. Release the file before
            // charging its replacement to the same account.
            drop(text);
            let shim = crate::module_loader::admit_source(
                self.loader.resource_account(),
                &url,
                commonjs_module_shim(&url, &names),
            )?;
            self.compile_fragment(&url, kind, &shim, optional_dynamic, None)?;
            shim
        } else {
            text
        };
        self.module_sources.insert(url, text);
        Ok(())
    }

    fn compile_fragment(
        &mut self,
        url: &str,
        kind: SourceKind,
        text: &str,
        optional_dynamic: bool,
        program: Option<&Program<'_>>,
    ) -> Result<(), GraphError> {
        let is_web = self.loader.web_modules().is_some();
        let key = self
            .cache
            .as_ref()
            .map(|_| crate::compile_cache::cache_key(text, kind, &format!("<module>{url}")));
        let cached = self
            .cache
            .as_ref()
            .zip(key.as_ref())
            .and_then(|(cache, key)| {
                let bytes = cache.load_bytes(key)?;
                let (compiled, rest) = decode_cached_module(&bytes, url)?;
                rest.is_empty().then_some((compiled, None))
            })
            .or_else(|| self.loader.web_modules()?.take_compiled(url, text));
        let prior = if let Some((compiled, kept)) = cached {
            let resolved =
                self.resolve_requests(url, &compiled.metadata.imports, is_web, optional_dynamic)?;
            if resolved.unchanged {
                if let Some(script) = kept {
                    self.kept.push((url.to_owned(), script));
                }
                self.schedule(resolved.queued);
                self.nodes.insert(url.to_owned(), compiled);
                return Ok(());
            }
            // Targets changed. Reuse the sources already loaded for the same requests.
            Some((compiled.metadata.imports, resolved))
        } else {
            None
        };
        let loader = self.loader;
        let timing_enabled = self.timings.is_some();
        let compile_program = |program: &Program<'_>| {
            let analysis = analyze_module(program).map_err(|error| GraphError::Parse {
                url: url.to_owned(),
                error,
            })?;
            let ResolvedRequests {
                imports: resolved_imports,
                queued,
                ..
            } = match prior {
                Some((old, resolved))
                    if old.len() == analysis.imports.len()
                        && old.iter().zip(&analysis.imports).all(|(a, b)| {
                            a.specifier == b.specifier
                                && a.attr_type == b.attr_type
                                && a.kind == b.kind
                        }) =>
                {
                    resolved
                }
                _ => self.resolve_requests(url, &analysis.imports, is_web, optional_dynamic)?,
            };
            let host = ModuleHostInfo {
                module_url: url.to_owned(),
                resolved_imports,
            };
            let compile_started = timing_enabled.then(Instant::now);
            let compiled =
                compile_module_program(program, kind, analysis, host, crate::LAZY_FUNCTIONS);
            if let Some(started) = compile_started {
                self.add_compile_time(started.elapsed());
            }
            let compiled = compiled.map_err(|error| GraphError::Compile {
                url: url.to_owned(),
                error,
            })?;
            Ok::<_, GraphError>((compiled, queued))
        };
        let (compiled, queued) = if let Some(program) = program {
            compile_program(program)?
        } else {
            let (compiled, elapsed) =
                parse_module(loader, url, kind, text, timing_enabled, |program, _| {
                    compile_program(program)
                })?;
            self.add_parse_time(elapsed);
            compiled
        };
        if let (Some(cache), Some(key)) = (&self.cache, &key)
            && let Some(bytes) = encode_cached_module(&compiled, &[])
        {
            cache.store_bytes(key, &bytes);
        }
        self.schedule(queued);
        self.nodes.insert(url.to_owned(), compiled);
        Ok(())
    }

    /// Commit discoveries only after successful compilation. A failed
    /// speculative module must not publish any of its dependencies.
    fn schedule(&mut self, queued: IndexMap<String, (PendingSource, bool)>) {
        for (url, (source, optional)) in queued {
            if optional {
                self.preloads.insert(url, source);
            } else {
                self.required.insert(url, source);
            }
        }
    }

    /// A pending preload can become a required module before it runs. Move
    /// its source so a syntax error fails linking before any JS executes.
    fn discovered(&mut self, target: &str, optional: bool) -> bool {
        if self.nodes.contains_key(target) || self.required.contains_key(target) {
            return true;
        }
        if optional {
            return self.preloads.contains_key(target);
        }
        if let Some((url, source)) = self.preloads.swap_remove_entry(target) {
            self.required.insert(url, source);
            return true;
        }
        false
    }

    /// Resolve one module's requests: the import map it compiles against,
    /// and the sources still to load.
    fn resolve_requests(
        &mut self,
        url: &str,
        requests: &[CompiledImport],
        is_web: bool,
        optional_dynamic: bool,
    ) -> Result<ResolvedRequests, GraphError> {
        let mut resolved_imports: HashMap<ImportRequest, String> = HashMap::new();
        let mut queued = IndexMap::new();
        let mut unchanged = true;
        for request in requests {
            let dynamic = request.kind == CompiledImportKind::DynamicLiteral;
            let key = ImportRequest::new(request.specifier.clone(), request.attr_type.clone());
            let slot = match resolved_imports.entry(key) {
                std::collections::hash_map::Entry::Occupied(slot) => {
                    unchanged &= request.target.as_ref() == Some(slot.get());
                    continue;
                }
                std::collections::hash_map::Entry::Vacant(slot) => slot,
            };
            if dynamic && (is_web || !dynamic_literal_should_preload(&request.specifier)) {
                unchanged &= request.target.is_none();
                continue;
            }
            self.check_interrupted()?;
            let optional = optional_dynamic || dynamic;
            // An import attribute names the format outright, so it
            // decides how the file is read whatever it is called. The
            // attribute is part of the module-map key, so each type gets
            // its own marker URL and its own synthesised module node.
            // Resolution accepts extension-less fixture paths the normal
            // probing resolver would reject.
            if let Some(kind) = request.attr_type.as_deref() {
                let format =
                    crate::data_modules::DataFormat::from_attribute(kind).ok_or_else(|| {
                        GraphError::Loader(LoaderError::Load {
                            url: url.to_string(),
                            message: format!(
                                "unsupported import attribute type {kind:?} for '{}'",
                                request.specifier
                            ),
                        })
                    })?;
                let base = match self.resolve(&request.specifier, Some(url)) {
                    Ok(target) => target,
                    Err(_) => {
                        resolve_plain_relative_file(&request.specifier, url).ok_or_else(|| {
                            GraphError::Loader(LoaderError::Resolve {
                                specifier: request.specifier.clone(),
                                referrer: url.to_string(),
                                message: "data module not found".to_string(),
                            })
                        })?
                    }
                };
                let target = format!("{base}{MODULE_TYPE_MARKER}{kind}");
                unchanged &= request.target.as_ref() == Some(&target);
                slot.insert(target.clone());
                if target != url
                    && !queued.contains_key(&target)
                    && !self.discovered(&target, optional)
                {
                    let raw = self.read_data_file(&base)?;
                    let shim =
                        crate::data_modules::data_module_source(format, &raw).map_err(|error| {
                            GraphError::Loader(LoaderError::Load {
                                url: base.clone(),
                                message: error.message,
                            })
                        })?;
                    let shim = crate::module_loader::admit_source(
                        self.loader.resource_account(),
                        &target,
                        shim,
                    )
                    .map_err(GraphError::Loader)?;
                    queued.insert(
                        target,
                        (
                            PendingSource {
                                kind: SourceKind::JavaScript,
                                text: shim,
                            },
                            optional,
                        ),
                    );
                }
                continue;
            }
            let requested_target = match self.resolve(&request.specifier, Some(url)) {
                Ok(target) => target,
                Err(
                    LoaderError::Resolve { .. }
                    | LoaderError::UnknownBuiltin { .. }
                    | LoaderError::PackageNotFound { .. },
                ) if dynamic => {
                    unchanged &= request.target.is_none();
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let target = if requested_target == url
                || queued.contains_key(&requested_target)
                || self.discovered(&requested_target, optional)
            {
                requested_target
            } else {
                let loaded = self.load_resolved(requested_target.clone())?;
                let target = loaded.url;
                // A redirect can converge on a different, already scheduled URL.
                if target == requested_target
                    || (target != url
                        && !queued.contains_key(&target)
                        && !self.discovered(&target, optional))
                {
                    queued.insert(
                        target.clone(),
                        (
                            PendingSource {
                                kind: loaded.kind,
                                text: loaded.text,
                            },
                            optional,
                        ),
                    );
                }
                target
            };
            unchanged &= request.target.as_ref() == Some(&target);
            slot.insert(target);
        }
        Ok(ResolvedRequests {
            unchanged,
            imports: resolved_imports,
            queued,
        })
    }

    fn insert_dynamic_failure_node(
        &mut self,
        url: String,
        err: &GraphError,
    ) -> Result<(), GraphError> {
        if self.nodes.contains_key(&url) {
            return Ok(());
        }
        let fragment = dynamic_failure_fragment(self.loader.resource_account(), &url, err)?;
        self.nodes.insert(
            url,
            CompiledModule {
                bytecode: fragment,
                metadata: CompiledModuleMetadata::default(),
            },
        );
        Ok(())
    }
}

/// The callback may lower the parsed program immediately. Only a generated
/// CommonJS shim needs another parse, under its own input lease.
fn parse_module<R>(
    loader: &ModuleLoader,
    url: &str,
    kind: SourceKind,
    text: &str,
    timed: bool,
    lower: impl FnOnce(&Program<'_>, bool) -> Result<R, GraphError>,
) -> Result<(R, Duration), GraphError> {
    let _input = reserve_compilation(loader.resource_account(), text)?;
    if let Some(web) = loader.web_modules() {
        web.note_parse();
    }
    let (result, elapsed) =
        otter_syntax::with_file_program(text, kind, timed, lower).map_err(|error| {
            GraphError::Parse {
                url: url.to_owned(),
                error,
            }
        })?;
    Ok((result?, elapsed))
}

fn reserve_compilation(
    account: &otter_resource::ResourceAccount,
    text: &str,
) -> Result<otter_resource::ResourceLease, GraphError> {
    account
        .reserve_compilation(text)
        .map_err(|error| GraphError::Loader(LoaderError::Resource { error }))
}

fn dynamic_failure_fragment(
    account: &otter_resource::ResourceAccount,
    url: &str,
    err: &GraphError,
) -> Result<BytecodeModule, GraphError> {
    let literal = |text: &str| {
        serde_json::to_string(text).unwrap_or_else(|_| "\"dynamic import failed\"".to_string())
    };
    let node_error = match err {
        GraphError::Loader(error) => error.node_error(),
        _ => None,
    };
    let source = match node_error {
        // What Node throws for it, code and all.
        Some((code, message)) => format!(
            "const error = new Error({}); error.code = {}; throw error;",
            literal(&message),
            literal(code),
        ),
        None => {
            let ctor = err.exception_kind().class_name();
            let message = format!("dynamic import: load failed for \"{url}\": {err:?}");
            format!("throw new {ctor}({});", literal(&message))
        }
    };
    let _input = reserve_compilation(account, &source)?;
    with_program(&source, SourceKind::JavaScript, |program| {
        let host = ModuleHostInfo {
            module_url: url.to_string(),
            resolved_imports: HashMap::new(),
        };
        compile_module_program(
            program,
            SourceKind::JavaScript,
            analyze_module(program).map_err(|error| GraphError::Parse {
                url: url.to_owned(),
                error,
            })?,
            host,
            otter_compiler::CompileOptions::default(),
        )
        .map_err(|error| GraphError::Compile {
            url: url.to_string(),
            error,
        })
    })
    .map_err(|error| GraphError::Parse {
        url: url.to_string(),
        error,
    })?
    .map(|compiled| compiled.bytecode)
}

impl GraphError {
    pub(super) fn exception_kind(&self) -> otter_vm::ErrorKind {
        use otter_vm::ErrorKind;
        match self {
            Self::Interrupted | Self::Link(_) | Self::InvalidBytecode(_) => ErrorKind::Error,
            Self::Parse { .. }
            | Self::Resolution { .. }
            | Self::Compile {
                error: CompileError::Syntax { .. },
                ..
            } => ErrorKind::SyntaxError,
            Self::Compile { .. } | Self::Loader(_) => ErrorKind::TypeError,
        }
    }
}

impl From<BytecodeRebaseError> for GraphError {
    fn from(error: BytecodeRebaseError) -> Self {
        match error {
            BytecodeRebaseError::Allocation(error) => Self::Loader(LoaderError::Resource { error }),
            other => Self::Link(other),
        }
    }
}

/// Owned dependency request used by the async remote prefetch phase.
#[derive(Debug, Clone)]
pub(crate) struct PrefetchRequest {
    pub(crate) specifier: String,
    /// A literal `import("…")` target rather than a static request.
    pub(crate) dynamic: bool,
    /// Whether an import attribute made this a data file, which has no
    /// imports of its own to follow.
    pub(crate) data: bool,
}

fn prefetch_requests(imports: &[CompiledImport]) -> Vec<PrefetchRequest> {
    imports
        .iter()
        .filter_map(|request| {
            let dynamic = request.kind == CompiledImportKind::DynamicLiteral;
            if dynamic && !dynamic_literal_should_preload(&request.specifier) {
                return None;
            }
            Some(PrefetchRequest {
                specifier: request.specifier.clone(),
                dynamic,
                data: request.attr_type.is_some(),
            })
        })
        .collect()
}

/// What one parse of a delivered web module yields: the requests the walk
/// follows and, when every static import resolved and the module compiled,
/// the compile its graph takes instead of parsing again.
pub(crate) struct WebModuleScan {
    pub(crate) requests: Vec<PrefetchRequest>,
    pub(crate) compiled: Option<CompiledModule>,
}

/// First bytes of every web-module code cache.
const WEB_MODULE_CACHE_MAGIC: &[u8; 8] = b"ottermc\0";

/// The key a web module's code cache is valid for: the compiler, the
/// engine, the exact text and the URL it was compiled as.
fn web_module_cache_key(text: &str, url: &str) -> crate::compile_cache::CompileCacheKey {
    crate::compile_cache::cache_key(text, SourceKind::JavaScript, &format!("<web-module>{url}"))
}

/// A web entry adds a text/URL key before the common module payload.
/// First-call bodies follow it when saved by `crate::code_cache::with_bodies`.
pub(crate) fn encode_web_module_cache(
    text: &str,
    url: &str,
    compiled: &CompiledModule,
) -> Option<Vec<u8>> {
    let key = web_module_cache_key(text, url);
    encode_cached_module(compiled, &[WEB_MODULE_CACHE_MAGIC, key.as_str().as_bytes()])
}

/// The web module `bytes` hold for exactly this text and URL, decoded and
/// verified, with its first-call bodies; `None` for bytes of another
/// compile, engine or text.
pub(crate) fn decode_web_module_cache(
    bytes: &[u8],
    text: &str,
    url: &str,
) -> Option<(WebModuleScan, crate::lazy_body_cache::KeptScript)> {
    let key = web_module_cache_key(text, url);
    let rest = bytes.strip_prefix(WEB_MODULE_CACHE_MAGIC.as_slice())?;
    let rest = rest.strip_prefix(key.as_str().as_bytes())?;
    let (compiled, rest) = decode_cached_module(rest, url)?;
    let kept =
        crate::lazy_body_cache::KeptScript::decode(&bytes[..bytes.len() - rest.len()], rest)?;
    Some((
        WebModuleScan {
            requests: prefetch_requests(&compiled.metadata.imports),
            compiled: Some(compiled),
        },
        kept,
    ))
}

/// Parse the web module `url` once: collect its requests and compile it
/// against the targets `resolve` gives its static imports.
///
/// A request with an import attribute, an unresolved specifier or a compile
/// error leaves the module uncompiled; the graph then compiles it itself and
/// reports what went wrong.
pub(crate) fn scan_web_module(
    text: &str,
    url: &str,
    resolve: impl Fn(&str) -> Option<String>,
) -> Result<WebModuleScan, String> {
    with_program(text, SourceKind::JavaScript, |program| {
        let analysis = analyze_module(program)?;
        let prefetch = prefetch_requests(&analysis.imports);
        let compiled = (|| {
            let mut resolved_imports = HashMap::new();
            for request in &analysis.imports {
                if request.kind == CompiledImportKind::DynamicLiteral {
                    continue;
                }
                if request.attr_type.is_some() {
                    return None;
                }
                let key = ImportRequest::plain(&request.specifier);
                if let std::collections::hash_map::Entry::Vacant(slot) = resolved_imports.entry(key)
                {
                    slot.insert(resolve(&request.specifier)?);
                }
            }
            let host = ModuleHostInfo {
                module_url: url.to_owned(),
                resolved_imports,
            };
            compile_module_program(
                program,
                SourceKind::JavaScript,
                analysis,
                host,
                crate::LAZY_FUNCTIONS,
            )
            .ok()
        })();
        Ok(WebModuleScan {
            requests: prefetch,
            compiled,
        })
    })
    .and_then(|result| result)
    .map_err(|error| error.to_string())
}

/// Parse one module off the async executor and return its literal dependency
/// requests. Resolution and host I/O remain separate phases.
pub(crate) fn scan_module_requests(
    text: otter_resource::SharedSource,
    kind: SourceKind,
) -> Result<Vec<PrefetchRequest>, GraphError> {
    with_program(&text, kind, |program| {
        analyze_module(program)
            .map(|analysis| prefetch_requests(&analysis.imports))
            .map_err(|error| GraphError::Parse {
                url: "<module-prefetch>".to_owned(),
                error,
            })
    })
    .map_err(|error| GraphError::Parse {
        url: "<module-prefetch>".to_string(),
        error,
    })?
}

/// Module-map key prefix distinguishing a `with { type: "…" }` variant of a
/// URL from its JavaScript-module variant, and one type from another.
/// Stripped nowhere — the synthesised node carries its full shim source, so
/// the marker URL is never read from disk.
const MODULE_TYPE_MARKER: &str = "#otter-module-type=";

/// Join a relative specifier against the referrer's directory and
/// canonicalise, without extension probing — text-module fixtures
/// commonly have no extension at all.
fn resolve_plain_relative_file(specifier: &str, referrer_url: &str) -> Option<String> {
    let referrer_path = referrer_url.strip_prefix("file://")?;
    let dir = Path::new(referrer_path).parent()?;
    let joined = dir.join(specifier);
    let canonical = std::fs::canonicalize(&joined).ok()?;
    Some(format!("file://{}", canonical.display()))
}

fn dynamic_literal_should_preload(specifier: &str) -> bool {
    specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier.starts_with('/')
        || specifier.starts_with("file://")
        || specifier.starts_with("http://")
        || specifier.starts_with("https://")
}

/// Names a CommonJS file assigns onto its exports, in first-seen order.
///
/// This is the same job `cjs-module-lexer` does for Node: an `import` of a
/// CommonJS file needs the names up front, because ES module linking resolves
/// bindings before anything runs. Recognized shapes are the ones that carry a
/// statically visible name — `exports.x = …`, `module.exports.x = …`,
/// `module.exports = { x }`, and `Object.defineProperty(exports, "x", …)`.
fn commonjs_export_names(program: &Program<'_>) -> Vec<String> {
    use oxc_ast::ast::{Expression, MemberExpression, ObjectPropertyKind};
    use oxc_ast_visit::Visit;

    #[derive(Default)]
    struct ExportNameFinder {
        names: Vec<String>,
    }

    impl ExportNameFinder {
        fn push(&mut self, name: &str) {
            if !is_identifier_name(name) || self.names.iter().any(|seen| seen == name) {
                return;
            }
            self.names.push(name.to_string());
        }

        /// `exports` or `module.exports` — the two objects a name can land on.
        fn is_exports_target(expression: &Expression<'_>) -> bool {
            match expression {
                Expression::Identifier(identifier) => identifier.name == "exports",
                Expression::StaticMemberExpression(member) => {
                    member.property.name == "exports"
                        && matches!(
                            &member.object,
                            Expression::Identifier(object) if object.name == "module"
                        )
                }
                _ => false,
            }
        }
    }

    impl<'a> Visit<'a> for ExportNameFinder {
        fn visit_assignment_expression(&mut self, node: &oxc_ast::ast::AssignmentExpression<'a>) {
            if let Some(MemberExpression::StaticMemberExpression(member)) =
                node.left.as_member_expression()
                && Self::is_exports_target(&member.object)
            {
                self.push(member.property.name.as_str());
            }
            // `module.exports = { a, b }` publishes each key.
            if node
                .left
                .as_simple_assignment_target()
                .and_then(|target| target.as_member_expression())
                .is_some_and(|member| match member {
                    MemberExpression::StaticMemberExpression(member) => {
                        member.property.name == "exports"
                            && matches!(
                                &member.object,
                                Expression::Identifier(object) if object.name == "module"
                            )
                    }
                    _ => false,
                })
                && let Expression::ObjectExpression(object) = &node.right
            {
                for property in &object.properties {
                    if let ObjectPropertyKind::ObjectProperty(property) = property
                        && let Some(name) = property.key.static_name()
                        && let Some(name) = name.as_str()
                    {
                        self.push(name);
                    }
                }
            }
            oxc_ast_visit::walk::walk_assignment_expression(self, node);
        }

        fn visit_call_expression(&mut self, node: &oxc_ast::ast::CallExpression<'a>) {
            if let Expression::StaticMemberExpression(callee) = &node.callee
                && callee.property.name == "defineProperty"
                && matches!(&callee.object, Expression::Identifier(object) if object.name == "Object")
                && node.arguments.len() >= 2
                && node
                    .arguments
                    .first()
                    .and_then(|argument| argument.as_expression())
                    .is_some_and(Self::is_exports_target)
                && let Some(Expression::StringLiteral(name)) = node
                    .arguments
                    .get(1)
                    .and_then(|argument| argument.as_expression())
                && let Some(name) = name.value.as_str()
            {
                self.push(name);
            }
            oxc_ast_visit::walk::walk_call_expression(self, node);
        }
    }

    let mut finder = ExportNameFinder::default();
    finder.visit_program(program);
    finder.names
}

/// Whether `name` can be written as an export binding. Reserved words and
/// anything that is not an identifier are skipped: they are still reachable
/// through the default export.
fn is_identifier_name(name: &str) -> bool {
    const RESERVED: &[&str] = &[
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "function",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "interface",
        "let",
        "new",
        "null",
        "package",
        "private",
        "protected",
        "public",
        "return",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "yield",
    ];
    let mut characters = name.chars();
    let valid = characters
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_' || first == '$')
        && characters
            .all(|character| character.is_alphanumeric() || character == '_' || character == '$');
    valid && !RESERVED.contains(&name)
}

/// Wrap a CommonJS file as an ES module: `default` is its `module.exports` and
/// each statically visible name becomes a named export.
///
/// Node presents a CommonJS file to an `import` exactly this way, and the
/// corpus depends on it heavily — `import { gcUntil } from '../common/gc.js'`
/// is a CommonJS file imported from an ES module.
fn commonjs_module_shim(url: &str, names: &[String]) -> String {
    // `require` takes a path, not a URL.
    let path = url.strip_prefix("file://").unwrap_or(url);
    let url_literal = serde_json::to_string(path).unwrap_or_else(|_| "\"\"".to_string());
    let mut source = String::new();
    source.push_str("import __otterModule from \"node:module\";\n");
    source.push_str(&format!(
        "const __otterCommonJs = __otterModule.createRequire({url_literal})({url_literal});\n"
    ));
    source.push_str("export default __otterCommonJs;\n");
    for name in names {
        source.push_str(&format!(
            "export const {name} = __otterCommonJs[{}];\n",
            serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_string())
        ));
    }
    source
}

/// Admitted module graph, source owners and entry URL.
#[derive(Debug)]
pub struct LinkedProgram {
    /// Unified bytecode module. `<entry>` is at function id 0;
    /// every module's `<module-init>` follows at ids picked by
    /// the linker.
    pub module: otter_bytecode::VerifiedBytecodeModule,
    /// Canonical URL of the entry module — useful for telemetry.
    pub entry_url: String,
    /// Per-source compiler metadata for linked modules before bytecode merge.
    pub metadata: Vec<CompiledModuleMetadata>,
    /// Live export destinations indexed by canonical module URL.
    pub resolved_exports: BTreeMap<String, LinkedExports>,
    /// `module_url → verbatim source text` for every real compiled
    /// module. The runtime registers these with the interpreter before
    /// evaluation so frame spans resolve to `(line, column)`.
    pub module_sources: BTreeMap<String, otter_resource::SharedSource>,
    /// Only delivered fragments whose requests still resolve identically.
    pub(crate) kept: Vec<(String, crate::lazy_body_cache::KeptScript)>,
}

/// Top-level entry: load the dependency graph rooted at `entry_path`,
/// compile every reachable module, and link them into one
/// [`LinkedProgram`] ready for the interpreter.
///
/// # Algorithm
/// 1. Load the entry source through `loader`.
/// 2. Compile required fragments before any speculative imports via
///    [`compile_module_program`].
/// 3. Resolve live exports and validate named imports.
/// 4. The compiler links resolved fragments in dependency order.
/// 5. Emit one evaluation of the entry module and await its gate for
///    async graphs. The VM instantiates environments and drives dependencies.
///
/// # Errors
/// See [`GraphError`].
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-link>
/// - <https://tc39.es/ecma262/#sec-cyclic-module-records>
pub fn load_program(loader: &ModuleLoader, entry_path: &Path) -> Result<LinkedProgram, GraphError> {
    load_program_inner(loader, entry_path, None, None, true).map(|(linked, _)| linked)
}

/// Load and link the graph rooted at a module an `import()` named.
///
/// Same work as [`load_program`], except that the root is a module being
/// imported: a CommonJS file there gets the interop namespace an `import` of
/// one gets anywhere else, rather than being read as the module a caller named
/// on the command line.
///
/// # Errors
/// See [`GraphError`].
pub fn load_imported_module(
    loader: &ModuleLoader,
    entry_path: &Path,
) -> Result<LinkedProgram, GraphError> {
    load_program_inner(loader, entry_path, None, None, false).map(|(linked, _)| linked)
}

pub(crate) fn load_program_interruptible(
    loader: &ModuleLoader,
    entry_path: &Path,
    interrupt: otter_vm::InterruptFlag,
) -> Result<LinkedProgram, GraphError> {
    load_program_inner(loader, entry_path, None, Some(interrupt), true).map(|(linked, _)| linked)
}

/// Load and link a module graph from an already-available entry source.
///
/// Dependencies still resolve and load through `loader`, relative to
/// `entry.url`. This is the browser/server embedding path for HTTP modules and
/// virtual sources: the entry is never written to a temporary file and its
/// canonical URL is retained in `import.meta.url`, diagnostics, and relative
/// import resolution.
///
/// # Errors
/// Returns [`GraphError`] for an invalid entry URL, dependency load failure,
/// parse/compile failure, or link failure.
pub fn load_program_source(
    loader: &ModuleLoader,
    entry: crate::module_loader::ResolvedSource,
) -> Result<LinkedProgram, GraphError> {
    load_program_source_with_interrupt(loader, entry, None)
}

pub(crate) fn load_program_source_with_interrupt(
    loader: &ModuleLoader,
    entry: crate::module_loader::ResolvedSource,
    interrupt: Option<otter_vm::InterruptFlag>,
) -> Result<LinkedProgram, GraphError> {
    url::Url::parse(&entry.url).map_err(|error| {
        GraphError::Loader(LoaderError::Resolve {
            specifier: entry.url.clone(),
            referrer: "<entry>".to_string(),
            message: format!("module entry URL must be absolute: {error}"),
        })
    })?;
    let mut builder = ModuleGraphBuilder::new(loader, entry.url, entry.kind, entry.text);
    builder.interrupt = interrupt;
    builder.build_with_timings().map(|(linked, _)| linked)
}

/// Load, compile, and link a module graph while recording phase timings.
///
/// This is an explicit benchmark/diagnostic path. [`load_program`] performs the
/// same work without clock reads or timing accumulation.
///
/// # Errors
/// See [`GraphError`].
pub fn load_program_profiled(
    loader: &ModuleLoader,
    entry_path: &Path,
) -> Result<(LinkedProgram, ModulePhaseTimings), GraphError> {
    let (linked, timings) = load_program_inner(
        loader,
        entry_path,
        Some(ModulePhaseTimings::default()),
        None,
        true,
    )?;
    Ok((linked, timings.expect("profiled graph carries timings")))
}

fn file_entry_url(entry_path: &Path) -> Result<String, LoaderError> {
    Ok(format!(
        "file://{}",
        std::fs::canonicalize(entry_path)
            .map_err(|e| LoaderError::Resolve {
                specifier: entry_path.display().to_string(),
                referrer: "<entry>".to_string(),
                message: e.to_string(),
            })?
            .display()
    ))
}

fn load_program_inner(
    loader: &ModuleLoader,
    entry_path: &Path,
    mut timings: Option<ModulePhaseTimings>,
    interrupt: Option<otter_vm::InterruptFlag>,
    entry_is_program: bool,
) -> Result<(LinkedProgram, Option<ModulePhaseTimings>), GraphError> {
    // Read the entry directly so the user sees clear errors when
    // the entry path is malformed before any specifier-resolution
    // logic runs.
    let resolve_started = timings.is_some().then(Instant::now);
    let entry_kind = otter_syntax::detect_file_source_kind(entry_path).ok_or_else(|| {
        LoaderError::Extension {
            url: format!("file://{}", entry_path.display()),
            extension: entry_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_string(),
        }
    })?;
    let entry_url = file_entry_url(entry_path)?;
    if let (Some(timings), Some(started)) = (&mut timings, resolve_started) {
        timings.resolve_time_ns = duration_ns(started.elapsed());
    }
    let load_started = timings.is_some().then(Instant::now);
    let entry_text = {
        let mut file = std::fs::File::open(entry_path).map_err(|e| LoaderError::Load {
            url: entry_url.clone(),
            message: e.to_string(),
        })?;
        otter_resource::SharedSource::read_utf8(loader.resource_account(), &mut file)
            .map_err(|error| LoaderError::source_error(&entry_url, error))?
    };
    if let (Some(timings), Some(started)) = (&mut timings, load_started) {
        timings.load_time_ns = duration_ns(started.elapsed());
    }

    let mut builder = ModuleGraphBuilder::new(loader, entry_url, entry_kind, entry_text);
    builder.timings = timings;
    builder.entry_is_program = entry_is_program;
    builder.interrupt = interrupt;
    builder.build_with_timings()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_links_fragments_with_exact_sources() {
        let dir = tempfile::tempdir().expect("tempdir");
        let entry_path = dir.path().join("entry.ts");
        let dep_path = dir.path().join("dep.ts");
        std::fs::write(
            &entry_path,
            "import { value } from './dep.ts'; export const out = value;",
        )
        .expect("write entry");
        std::fs::write(&dep_path, "export const value = 7;").expect("write dep");

        let loader = ModuleLoader::new(dir.path().to_path_buf());
        let entry_url = format!(
            "file://{}",
            std::fs::canonicalize(&entry_path).unwrap().display()
        );
        let entry_text = crate::module_loader::admit_source(
            loader.resource_account(),
            &entry_url,
            std::fs::read_to_string(&entry_path).unwrap(),
        )
        .unwrap();

        let (linked, timings) = ModuleGraphBuilder::new(
            &loader,
            entry_url.clone(),
            SourceKind::TypeScript,
            entry_text,
        )
        .build_with_timings()
        .expect("build graph");

        assert_eq!(timings, None);
        assert_eq!(linked.module_sources.len(), 2);
        assert!(linked.module_sources.contains_key(&entry_url));
        assert!(linked.module.module().function_source.is_none());
        assert_eq!(linked.entry_url, entry_url);
        let entry = &linked.module.module().functions[0];
        assert_eq!(entry.name, "<entry>");
        assert!(!entry.is_async);
        assert_eq!(entry.scratch, 1);
        assert_eq!(linked.module.module().module_inits.len(), 2);
        assert_eq!(linked.metadata.len(), 2);
    }

    #[test]
    fn unchanged_modules_load_from_the_compile_cache_while_their_imports_resolve_alike() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = tempfile::tempdir().expect("cache dir");
        // The cache publishes only into an owner-private root.
        std::fs::set_permissions(
            cache_dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .expect("private cache root");
        let entry_path = dir.path().join("entry.ts");
        std::fs::write(
            &entry_path,
            "import { value } from './dep'; export const out = value;",
        )
        .expect("write entry");
        std::fs::write(dir.path().join("dep.js"), "export const value = 1;").expect("write dep");
        let entry_url = format!(
            "file://{}",
            std::fs::canonicalize(&entry_path).unwrap().display()
        );
        // Each build is a fresh run: a new loader, so no file-system lookup
        // survives from the previous one.
        let build = || {
            let loader = ModuleLoader::new(dir.path().to_path_buf());
            let entry_text = crate::module_loader::admit_source(
                loader.resource_account(),
                &entry_url,
                std::fs::read_to_string(&entry_path).unwrap(),
            )
            .unwrap();
            let mut builder = ModuleGraphBuilder::new(
                &loader,
                entry_url.clone(),
                SourceKind::TypeScript,
                entry_text,
            );
            builder.timings = Some(ModulePhaseTimings::default());
            builder.cache = Some(crate::compile_cache::CompileCache::new(cache_dir.path()));
            let (graph, timings) = builder.build_with_timings().expect("build graph");
            let targets: Vec<String> = graph
                .module
                .module()
                .resolutions_for(&entry_url)
                .iter()
                .map(|edge| edge.target.rsplit('/').next().unwrap().to_owned())
                .collect();
            (targets, timings.expect("profiled"))
        };

        let (targets, cold) = build();
        assert_eq!(targets, ["dep.js"]);
        assert!(cold.parse_time_ns > 0 && cold.compile_time_ns > 0);
        let (targets, warm) = build();
        assert_eq!(targets, ["dep.js"]);
        assert_eq!((warm.parse_time_ns, warm.compile_time_ns), (0, 0));

        // A sibling the resolver now prefers changes the entry's import
        // target: its cached fragment names the old one and is recompiled.
        std::fs::write(dir.path().join("dep.ts"), "export const value = 2;").expect("write dep");
        let (targets, retargeted) = build();
        assert_eq!(targets, ["dep.ts"]);
        assert!(retargeted.compile_time_ns > 0);
    }

    #[test]
    fn profiled_load_reports_all_graph_phases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let entry_path = dir.path().join("entry.mjs");
        let dep_path = dir.path().join("dep.mjs");
        std::fs::write(
            &entry_path,
            "import { value } from './dep.mjs'; export const out = value;",
        )
        .expect("write entry");
        std::fs::write(&dep_path, "export const value = 7;").expect("write dep");

        let loader = ModuleLoader::new(dir.path().to_path_buf());
        let (linked, timings) = load_program_profiled(&loader, &entry_path).expect("profile graph");

        assert_eq!(linked.module.module().module_inits.len(), 2);
        assert!(timings.resolve_time_ns > 0);
        assert!(timings.load_time_ns > 0);
        assert!(timings.parse_time_ns > 0);
        assert!(timings.compile_time_ns > 0);
        assert!(timings.link_time_ns > 0);
        assert_eq!(timings.execute_time_ns, 0);
    }
}
