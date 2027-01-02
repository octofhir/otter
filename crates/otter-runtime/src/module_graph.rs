//! Build and link source modules into one executable graph.
//!
//! The compiler collects source facts once. The loader resolves its requests
//! directly from the compiled fragment, including after a cache hit.
//! The runtime freezes resolved dependencies and exports. The compiler
//! relocates its fragments in static post-order.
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
//! - Static imports have stable source-local ordinals. The
//!   loader supplies canonical targets before exports and bytecode link.
//!   The cache holds unresolved fragments only. No host URL decision
//!   participates in lowering, including availability of literal preloads.
//! - Literal dynamic-import target failures use a compiler-emitted throwing
//!   module init so the eventual `import()` rejects instead of failing the
//!   entry graph; one whose specifier does not resolve is left to the call,
//!   which resolves it when it runs and rejects then, with Node's error when
//!   Node has one ([`LoaderError::node_error`]).
//! - The cache holds one fragment per source and grammar policy. CommonJS
//!   export discovery and initializer emission belong to the compiler.
//! - Linking is deterministic — modules visit in the order their
//!   imports first appear so the merged function table reflects
//!   source-graph topology.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-cyclic-module-records>
//! - `otter_vm::Interpreter::evaluate_module` drives the linked graph.

mod exports;
mod prepare;
mod requests;
pub(crate) use prepare::ModulePreparation;
use requests::RemoteImport;
pub(crate) use requests::{data_variant, load_import};

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

pub use exports::LinkedExports;
use indexmap::IndexMap;
use otter_bytecode::BytecodeRebaseError;
use otter_compiler::{CompileError, CompiledModule, CompiledModuleMetadata, ParsedFile};
use otter_syntax::{SourceKind, SyntaxError};

use crate::module_loader::{LoaderError, ModuleLoadCancellation, ModuleLoader, ResolvedSource};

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

pub(super) fn duration_ns(duration: Duration) -> u64 {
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

/// Disk and web entries share a single unlinked module payload. Spans,
/// source identity and source kind are already present in the bytecode.
fn encode_cached_module(compiled: &CompiledModule, prefix: &[&[u8]]) -> Option<Vec<u8>> {
    let aux = serde_json::to_vec(&compiled.exports).ok()?;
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
    compiled.exports = serde_json::from_slice(aux).ok()?;
    // The bytecode verifier checked local bindings and phases. Only the
    // references from the separate export declarations still need admission.
    if !compiled
        .exports
        .iter()
        .all(|export| export.valid_for(&compiled.bytecode))
    {
        return None;
    }
    Some((compiled, rest))
}

/// Owns the scheduling queues, fragments and source handles until they
/// move directly into one linked program.
pub(super) struct ModuleGraphBuilder {
    /// Only asynchronous preparation can suspend on network requests.
    cancellation: Option<ModuleLoadCancellation>,
    remote: IndexMap<String, Vec<RemoteImport>>,
    entry_url: String,
    /// A discovered host has no source fragment or executable initializer.
    nodes: BTreeMap<String, Option<CompiledModule>>,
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

impl ModuleGraphBuilder {
    fn new(
        loader: &ModuleLoader,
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

    fn empty(loader: &ModuleLoader, entry_url: String) -> Self {
        Self {
            cancellation: None,
            remote: IndexMap::new(),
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
        loader: &ModuleLoader,
        path: &Path,
        source: &crate::SourceInput,
        file: ParsedFile<'_>,
        interrupt: otter_vm::InterruptFlag,
    ) -> Result<(Self, CompiledModule), GraphError> {
        let url = file_entry_url(path)?;
        let mut graph = Self::empty(loader, url.clone());
        graph.interrupt = Some(interrupt);
        graph.check_interrupted()?;
        let compiled =
            graph.compile_fragment(loader, &url, source.kind, &source.text, Some(file))?;
        Ok((graph, compiled))
    }

    pub(super) fn finish_file(
        mut self,
        loader: &ModuleLoader,
        text: String,
        compiled: CompiledModule,
    ) -> Result<LinkedProgram, GraphError> {
        let source =
            crate::module_loader::admit_source(loader.resource_account(), &self.entry_url, text)?;
        let url = self.entry_url.clone();
        self.bind_fragment(loader, &url, compiled, None, false)?;
        self.module_sources.insert(url, source);
        self.build_with_timings(loader).map(|(linked, _)| linked)
    }

    fn check_interrupted(&self) -> Result<(), GraphError> {
        if self
            .cancellation
            .as_ref()
            .is_some_and(ModuleLoadCancellation::is_cancelled)
            || self
                .interrupt
                .as_ref()
                .is_some_and(otter_vm::InterruptFlag::is_set)
        {
            Err(GraphError::Interrupted)
        } else {
            Ok(())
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

    fn build_with_timings(
        mut self,
        loader: &ModuleLoader,
    ) -> Result<(LinkedProgram, Option<ModulePhaseTimings>), GraphError> {
        self.drain(loader)?;
        self.link()
    }

    /// Exhaust available static work before speculative imports. A pending
    /// remote dependency may promote a preload, so do not start it early.
    fn drain(&mut self, loader: &ModuleLoader) -> Result<(), GraphError> {
        loop {
            let ((url, source), dynamic) = if let Some(entry) = self.required.pop() {
                (entry, false)
            } else if !self.remote.is_empty() {
                return Ok(());
            } else if let Some(entry) = self.preloads.pop() {
                (entry, true)
            } else {
                return Ok(());
            };
            self.check_interrupted()?;
            let url_for_error = dynamic.then(|| url.clone());
            if let Err(err) = self.load_one(loader, url, source.kind, source.text, dynamic) {
                // Account exhaustion must reach the host even for a speculative
                // import. A JS failure stub would turn it into a catchable error.
                if let Some(url_for_error) = url_for_error
                    && !matches!(
                        err,
                        GraphError::Interrupted | GraphError::Loader(LoaderError::Resource { .. })
                    )
                {
                    self.insert_dynamic_failure_node(url_for_error, &err)?;
                    continue;
                }
                return Err(err);
            }
        }
    }

    fn link(mut self) -> Result<(LinkedProgram, Option<ModulePhaseTimings>), GraphError> {
        self.check_interrupted()?;
        debug_assert!(self.remote.is_empty());
        let link_started = self.timings.is_some().then(Instant::now);
        let resolved_exports = exports::link(&self.nodes)?;
        let otter_compiler::LinkedModules {
            module,
            metadata,
            hosts,
        } = otter_compiler::link_modules(&self.entry_url, self.nodes)?;
        let module = otter_bytecode::VerifiedBytecodeModule::new(module)
            .map_err(|error| GraphError::InvalidBytecode(error.to_string()))?;
        if let (Some(timings), Some(started)) = (&mut self.timings, link_started) {
            timings.link_time_ns = duration_ns(started.elapsed());
        }
        Ok((
            LinkedProgram {
                module,
                metadata,
                hosts,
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
        loader: &ModuleLoader,
        url: String,
        kind: SourceKind,
        text: otter_resource::SharedSource,
        optional_dynamic: bool,
    ) -> Result<(), GraphError> {
        debug_assert!(!self.nodes.contains_key(&url));
        if loader.is_hosted_url(&url) {
            self.nodes.insert(url, None);
            return Ok(());
        }
        let (imports, prepared) = if let Some(scan) = loader
            .web_modules()
            .and_then(|web| web.take_scan(&url, &text))
        {
            let compiled = scan.compiled.map_err(|error| GraphError::Compile {
                url: url.clone(),
                error,
            })?;
            (Some(scan.imports), compiled)
        } else {
            (None, None)
        };
        let (compiled, kept) = match prepared {
            Some(hit) => hit,
            None => (
                self.compile_fragment(loader, &url, kind, &text, None)?,
                None,
            ),
        };
        self.bind_fragment(loader, &url, compiled, imports.as_deref(), optional_dynamic)?;
        if let Some(script) = kept {
            self.kept.push((url.clone(), script));
        }
        self.module_sources.insert(url, text);
        Ok(())
    }

    fn compile_fragment(
        &mut self,
        loader: &ModuleLoader,
        url: &str,
        kind: SourceKind,
        text: &str,
        parsed: Option<ParsedFile<'_>>,
    ) -> Result<CompiledModule, GraphError> {
        // Only untyped file dependencies need syntax detection. A module
        // can have no exports, and import() is also valid in CommonJS.
        let explicit_module = parsed.is_some()
            || (self.entry_is_program && url == self.entry_url)
            || loader.web_modules().is_some()
            || crate::module_loader::is_http_url(url)
            || crate::module_loader::is_data_url(url)
            || url.ends_with(".mjs")
            || url.ends_with(".mts")
            || crate::url_to_path(url).is_some_and(|path| {
                loader.package_type_for_path(&path)
                    == Some(crate::module_loader::LoaderPackageType::Module)
            });
        let key = self.cache.as_ref().map(|_| {
            let goal = if explicit_module { "module" } else { "import" };
            crate::compile_cache::cache_key(text, kind, &format!("<{goal}>{url}"))
        });
        if let Some((cache, key)) = self.cache.as_ref().zip(key.as_ref())
            && let Some(bytes) = cache.load_bytes(key)
            && let Some((compiled, rest)) = decode_cached_module(&bytes, url)
            && rest.is_empty()
        {
            return Ok(compiled);
        }
        let timed = self.timings.is_some();
        let mut lower = |file: ParsedFile<'_>| {
            let start = timed.then(Instant::now);
            let result = if explicit_module || file.has_module_syntax() {
                let analysis = file.module().map_err(|error| GraphError::Parse {
                    url: url.to_owned(),
                    error,
                })?;
                analysis.compile(url, crate::LAZY_FUNCTIONS)
            } else {
                let path = url.strip_prefix("file://").unwrap_or(url);
                file.commonjs_import(url, path)
            };
            if let Some(start) = start {
                self.add_compile_time(start.elapsed());
            }
            result.map_err(|error| GraphError::Compile {
                url: url.to_owned(),
                error,
            })
        };
        let compiled = if let Some(file) = parsed {
            lower(file)?
        } else {
            let (compiled, elapsed) = parse_module(loader, url, kind, text, timed, lower)?;
            self.add_parse_time(elapsed);
            compiled
        };
        if let Some((cache, key)) = self.cache.as_ref().zip(key.as_ref())
            && let Some(bytes) = encode_cached_module(&compiled, &[])
        {
            cache.store_bytes(key, &bytes);
        }
        Ok(compiled)
    }

    /// Only owned fragments reach dependency loading. No parser arena or
    /// compile reservation survives a read, resolver call or network request.
    fn bind_fragment(
        &mut self,
        loader: &ModuleLoader,
        url: &str,
        mut compiled: CompiledModule,
        imports: Option<&crate::web_modules::WebImports>,
        optional_dynamic: bool,
    ) -> Result<(), GraphError> {
        if let Some(group) = compiled.bytecode.module_resolutions.first_mut() {
            self.resolve_requests(loader, url, &mut group.edges, imports, optional_dynamic)?;
        }
        self.nodes.insert(url.to_owned(), Some(compiled));
        Ok(())
    }

    fn insert_dynamic_failure_node(
        &mut self,
        url: String,
        err: &GraphError,
    ) -> Result<(), GraphError> {
        if self.nodes.contains_key(&url) {
            return Ok(());
        }
        let node_error = match err {
            GraphError::Loader(error) => error.node_error(),
            _ => None,
        };
        let (kind, message, code) = match node_error {
            Some((code, message)) => (otter_vm::ErrorKind::Error, message, Some(code)),
            None => (
                err.exception_kind(),
                format!("dynamic import: load failed for {url:?}: {err:?}"),
                None,
            ),
        };
        let fragment =
            CompiledModule::failed_import(&url, kind, &message, code).map_err(|error| {
                GraphError::Compile {
                    url: url.clone(),
                    error,
                }
            })?;
        self.nodes.insert(url, Some(fragment));
        Ok(())
    }
}

/// Lower the borrowed program under the same input lease as its parse.
fn parse_module<R>(
    loader: &ModuleLoader,
    url: &str,
    kind: SourceKind,
    text: &str,
    timed: bool,
    lower: impl FnOnce(ParsedFile<'_>) -> Result<R, GraphError>,
) -> Result<(R, Duration), GraphError> {
    let _input = reserve_compilation(loader.resource_account(), text)?;
    if let Some(web) = loader.web_modules() {
        web.note_parse();
    }
    let (result, elapsed) =
        otter_compiler::with_file(text, kind, timed, lower).map_err(|error| GraphError::Parse {
            url: url.to_owned(),
            error,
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
) -> Option<(CompiledModule, crate::lazy_body_cache::KeptScript)> {
    let key = web_module_cache_key(text, url);
    let rest = bytes.strip_prefix(WEB_MODULE_CACHE_MAGIC.as_slice())?;
    let rest = rest.strip_prefix(key.as_str().as_bytes())?;
    let (compiled, rest) = decode_cached_module(rest, url)?;
    let kept =
        crate::lazy_body_cache::KeptScript::decode(&bytes[..bytes.len() - rest.len()], rest)?;
    Some((compiled, kept))
}

/// Admitted module graph, source owners and entry URL.
#[derive(Debug)]
pub struct LinkedProgram {
    /// Unified bytecode module. The graph enters by URL and has only source bodies.
    pub module: otter_bytecode::VerifiedBytecodeModule,
    /// Canonical URL of the entry module — useful for telemetry.
    pub entry_url: String,
    /// Per-source compiler metadata for linked modules before bytecode merge.
    pub metadata: Vec<CompiledModuleMetadata>,
    /// Ordered host installations, including any reachable through cycles.
    pub hosts: Vec<String>,
    /// Live export destinations indexed by canonical module URL.
    pub resolved_exports: BTreeMap<String, LinkedExports>,
    /// `module_url → verbatim source text` for every real compiled
    /// module. The runtime registers these with the interpreter before
    /// evaluation so frame spans resolve to `(line, column)`.
    pub module_sources: BTreeMap<String, otter_resource::SharedSource>,
    /// Lazy body fingerprints include the final graph’s resolved requests.
    pub(crate) kept: Vec<(String, crate::lazy_body_cache::KeptScript)>,
}

/// Top-level entry: load the dependency graph rooted at `entry_path`,
/// compile every reachable module, and link them into one
/// [`LinkedProgram`] ready for the interpreter.
///
/// # Algorithm
/// 1. Load the entry source through `loader`.
/// 2. Compile required fragments before any speculative imports via
///    [`otter_compiler::ModuleAnalysis::compile`].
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
    load_program_inner(loader, entry_path, None, None).map(|(linked, _)| linked)
}

pub(crate) fn load_program_interruptible(
    loader: &ModuleLoader,
    entry_path: &Path,
    interrupt: otter_vm::InterruptFlag,
) -> Result<LinkedProgram, GraphError> {
    load_program_inner(loader, entry_path, None, Some(interrupt)).map(|(linked, _)| linked)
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
    let mut builder = source_graph(loader, entry)?;
    builder.interrupt = interrupt;
    builder.build_with_timings(loader).map(|(linked, _)| linked)
}

fn source_graph(
    loader: &ModuleLoader,
    entry: ResolvedSource,
) -> Result<ModuleGraphBuilder, GraphError> {
    url::Url::parse(&entry.url).map_err(|error| {
        GraphError::Loader(LoaderError::Resolve {
            specifier: entry.url.clone(),
            referrer: "<entry>".to_string(),
            message: format!("module entry URL must be absolute: {error}"),
        })
    })?;
    Ok(ModuleGraphBuilder::new(
        loader, entry.url, entry.kind, entry.text,
    ))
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
    builder.interrupt = interrupt;
    builder.build_with_timings(loader)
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
        .build_with_timings(&loader)
        .expect("build graph");

        assert_eq!(timings, None);
        assert_eq!(linked.module_sources.len(), 2);
        assert!(linked.module_sources.contains_key(&entry_url));
        assert!(linked.module.module().function_source.is_none());
        assert_eq!(linked.entry_url, entry_url);
        let functions = &linked.module.module().functions;
        assert_eq!(functions.len(), 2);
        assert!(
            functions
                .iter()
                .all(|f| f.module_plan.is_some() && f.param_count == 0)
        );
        assert_eq!(
            linked.module.module().module_inits.as_ref().unwrap().len(),
            2
        );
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
            "import { value } from './dep'; export { value as out };",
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
            let (graph, timings) = builder.build_with_timings(&loader).expect("build graph");
            let linked = graph.module.module();
            assert_eq!(linked.functions.len(), 1, "dependency only");
            let entry = linked
                .module_inits
                .iter()
                .flatten()
                .find(|init| init.url == entry_url)
                .unwrap();
            assert_eq!(entry.function_id, None);
            let targets: Vec<String> = graph
                .module
                .module()
                .requests_for(&entry_url)
                .unwrap()
                .edges
                .iter()
                .map(|edge| {
                    edge.target
                        .as_deref()
                        .unwrap()
                        .rsplit('/')
                        .next()
                        .unwrap()
                        .to_owned()
                })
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

        assert_eq!(
            linked.module.module().module_inits.as_ref().unwrap().len(),
            2
        );
        assert!(timings.resolve_time_ns > 0);
        assert!(timings.load_time_ns > 0);
        assert!(timings.parse_time_ns > 0);
        assert!(timings.compile_time_ns > 0);
        assert!(timings.link_time_ns > 0);
        assert_eq!(timings.execute_time_ns, 0);
    }
}
