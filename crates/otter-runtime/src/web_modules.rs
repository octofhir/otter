//! Embedder-delivered ES module graphs for browser hosts.
//!
//! A browser cannot let its script engine fetch. The network, its cache,
//! redirects, MIME checks and request limits belong to the embedder, and the
//! thread a page's scripts run on must never wait on a socket. A
//! [`WebModuleMap`] is where the two meet: the embedder registers the
//! document's import map and delivers module sources into the map from its
//! own network, and the engine resolves, discovers, compiles and runs graphs
//! only from what was delivered.
//!
//! Loading a graph is two-phase and never blocks:
//!
//! 1. Prepare. [`WebModuleMap::graph_status`] walks the graph rooted at an
//!    entry the embedder delivered, parsing each delivered module once for
//!    its static requests and resolving them through the import map. It
//!    answers [`WebModuleGraph::Pending`] with the URLs that nobody has asked
//!    for yet (they are marked requested, so each is reported once), or
//!    [`WebModuleGraph::Ready`] once every module is present.
//! 2. Deliver. The embedder fetches those URLs however it likes and hands
//!    each result to [`WebModuleMap::deliver`], with the final URL after
//!    redirects, and repeats step 1.
//! 3. Run. Once ready, [`crate::Runtime::run_module_source`] compiles, links
//!    and evaluates the graph from the delivered sources.
//!
//! Dynamic `import()` takes the same path: the runtime parks the request,
//! [`crate::Runtime::web_module_fetches`] reports what it still needs, and
//! [`crate::Runtime::resume_web_dynamic_imports`] settles the promise once
//! the embedder delivered it.
//!
//! # Contents
//! - [`WebModuleMap`] — one document's module map, import map and base URL.
//! - [`WebModuleSource`] — one delivered response.
//! - [`WebModuleGraph`] — the answer of the prepare phase.
//! - [`WebModuleError`] — a fetch, parse or resolution failure in a graph.
//! - [`WebModuleCodeCache`] — a module's compiled form, for the embedder to
//!   keep beside the response ([`WebModuleMap::produce_code_caches`],
//!   `Runtime::web_module_code_caches`, [`WebModuleMap::deliver_cached`]).
//! - [`PreparedWebModule`] — a response parsed and compiled, or read back from
//!   its code cache, on any thread ([`WebModuleMap::prepare`]) and delivered
//!   with that work done ([`WebModuleMap::deliver_prepared`]).
//!
//! # Invariants
//! - The map is keyed by request URL and holds each response once, so two
//!   graphs, or two `import()` calls, that request the same URL share one
//!   fetch and one source (the HTML module map).
//! - Static requests resolve relative to the response URL once per import
//!   map. The walk and graph share the requested URLs. Only loading knows
//!   the final redirect targets, which the linker binds into the fragment.
//! - Prepared scans may arrive from another document or an earlier map.
//!   No serialized target is trusted as a current import-map decision.
//! - A module delivered with a code cache for its exact text, URL and this
//!   engine build is not parsed at all: the walk reads its requests and its
//!   compile from the bytes, which pass the bytecode verifier. Bytes that do
//!   not match are ignored and the module compiles as without them.
//! - Every module in a web graph is an ES module in JavaScript, whatever its
//!   URL looks like: there is no CommonJS detection and no TypeScript.
//! - Literal `import("…")` targets are not part of a static graph: they are
//!   fetched when the call runs, as browsers do.
//! - The engine never touches the filesystem or network for a web graph.
//!
//! # See also
//! - [`crate::import_map`] — specifier resolution.
//! - <https://html.spec.whatwg.org/multipage/webappapis.html#fetching-scripts>

use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock, Weak};

use url::Url;

use crate::import_map::{ImportMap, ImportMapResolveError};
use crate::lazy_body_cache::KeptScript;
use otter_bytecode::{ModuleRequestKind, ModuleResolution};
use otter_compiler::{CompiledModule, with_file};
use otter_syntax::SourceKind;

/// The fragment that keeps inline module scripts apart in the module map.
///
/// Every inline module script of a document has the document's base URL as
/// its URL, but each is its own module record. The map keys each one by the
/// base URL plus this marker and an ordinal; `import.meta.url` and specifier
/// resolution strip it again.
pub const INLINE_MODULE_MARKER: &str = "otter-inline-module=";

/// One delivered module response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebModuleSource {
    /// The URL the response came from, after redirects. Relative requests in
    /// the module resolve against it and it is the module's `import.meta.url`.
    pub final_url: String,
    /// The response's `Content-Type`, when known. The embedder has already
    /// checked that it is a JavaScript MIME type.
    pub content_type: Option<String>,
    /// The decoded module source.
    pub text: String,
}

/// Where a graph stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebModuleGraph {
    /// Every module of the graph was delivered.
    Ready,
    /// Modules are still outstanding. `fetch` lists the ones nobody asked for
    /// before this call; the others are already on their way.
    Pending {
        /// Request URLs the embedder should fetch now.
        fetch: Vec<String>,
    },
}

/// A graph that cannot be run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WebModuleError {
    /// A specifier did not resolve (a `TypeError` in the page).
    #[error("{message}")]
    Resolve {
        /// The module that made the request.
        referrer: String,
        /// The reason, naming the specifier.
        message: String,
    },
    /// A module's fetch failed (an `error` event on the script element).
    #[error("failed to load module {url}: {message}")]
    Fetch {
        /// The request URL.
        url: String,
        /// What the embedder reported.
        message: String,
    },
    /// A module does not parse (a `SyntaxError` in the page).
    #[error("{message}")]
    Parse {
        /// The module URL.
        url: String,
        /// The parser's diagnostic.
        message: String,
    },
}

/// One document's module map, shared between the embedder and its runtime.
///
/// Cheap to clone; clones share one map. `Send` and `Sync`, so the embedder
/// may deliver from whichever thread owns its network results.
#[derive(Clone, Default)]
pub struct WebModuleMap {
    state: Arc<RwLock<WebModuleState>>,
}

#[derive(Default)]
struct WebModuleState {
    import_map: Arc<ImportMap>,
    /// The document's base URL: what a request from a classic script, or
    /// from code with no module behind it, resolves against.
    document_base: Option<Url>,
    slots: HashMap<String, Slot>,
    /// Parses of delivered sources, by walks and by graphs.
    parses: u64,
    /// The embedder keeps code caches: fresh compiles are encoded for it.
    produce_code_caches: bool,
    /// Code caches encoded since the embedder last took them.
    fresh_code_caches: Vec<WebModuleCodeCache>,
    /// Every module whose bodies are kept: the URL it compiled as and the
    /// one it was requested as.
    kept_urls: Vec<(String, String)>,
}

/// The compiled form of one delivered module, for the embedder to keep
/// beside the response and hand back with it on a later load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebModuleCodeCache {
    /// The URL the module was requested as.
    pub request_url: String,
    /// The bytes [`WebModuleMap::deliver_cached`] takes back. They are this
    /// engine's own: valid only for the same engine build, module text and
    /// URL, and checked for exactly that before use.
    pub bytes: Vec<u8>,
}

/// One delivered response parsed and compiled — or read back from the code
/// cache an earlier load produced for it — by [`WebModuleMap::prepare`] on
/// any thread, for [`WebModuleMap::deliver_prepared`] to put in the map.
///
/// A browser has a module's bytes before its graph runs: preparing it as they
/// arrive takes the parse and compile off the thread that runs the page.
pub struct PreparedWebModule {
    source: WebModuleSource,
    /// The module's static requests and its compile, or the parse diagnostic.
    scan: Result<WebModuleScan, String>,
}

/// The graph consumes the fragment. The document keeps only the static
/// lookups and any lowering failure needed for later discovery walks.
pub(crate) struct WebModuleScan {
    pub(crate) imports: Arc<WebImports>,
    pub(crate) compiled:
        Result<Option<(CompiledModule, Option<KeptScript>)>, otter_compiler::CompileError>,
}

/// Requested URLs, before network redirects and module-type selection.
/// A scan belongs to a single immutable response (including its final URL).
/// A weak identity lets Arc::make_mut invalidate all scans on a map merge
/// without retaining any previous import map.
#[derive(Clone)]
pub(crate) struct WebImports {
    map: Weak<ImportMap>,
    targets: IndexMap<Arc<str>, Result<String, ImportMapResolveError>>,
}

impl WebImports {
    fn new(edges: &[ModuleResolution], url: &str, map: &Arc<ImportMap>) -> Arc<Self> {
        let mut targets = IndexMap::new();
        let base = Url::parse(strip_inline_marker(url));
        for edge in edges
            .iter()
            .take_while(|edge| edge.kind != ModuleRequestKind::Dynamic)
        {
            targets
                .entry(edge.specifier.clone())
                .or_insert_with(|| Self::lookup(map, url, &base, &edge.specifier));
        }
        Arc::new(Self {
            map: Arc::downgrade(map),
            targets,
        })
    }

    fn lookup(
        map: &ImportMap,
        url: &str,
        base: &Result<Url, url::ParseError>,
        specifier: &str,
    ) -> Result<String, ImportMapResolveError> {
        let base = base.as_ref().map_err(|error| ImportMapResolveError {
            message: format!("invalid module URL {url}: {error}"),
        })?;
        map.resolve(specifier, base).map(String::from)
    }

    pub(crate) fn get(&self, specifier: &str) -> Option<&Result<String, ImportMapResolveError>> {
        self.targets.get(specifier)
    }
}

impl WebModuleScan {
    fn refresh(&mut self, url: &str, map: &Arc<ImportMap>) {
        if self.imports.map.as_ptr() == Arc::as_ptr(map) {
            return;
        }
        let imports = Arc::make_mut(&mut self.imports);
        let base = Url::parse(strip_inline_marker(url));
        for (specifier, target) in &mut imports.targets {
            *target = WebImports::lookup(map, url, &base, specifier);
        }
        imports.map = Arc::downgrade(map);
    }
}

const _: fn() = || {
    fn send<T: Send>() {}
    send::<PreparedWebModule>();
};

enum Slot {
    Requested,
    Delivered(Box<Delivered>),
    Failed(String),
}

struct Delivered {
    source: WebModuleSource,
    scan: Option<Result<WebModuleScan, String>>,
    /// Code cache the embedder delivered with the response, until a walk
    /// uses or rejects it.
    code_cache: Option<Vec<u8>>,
}

impl std::fmt::Debug for WebModuleMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let modules = self.read().slots.len();
        f.debug_struct("WebModuleMap")
            .field("modules", &modules)
            .finish_non_exhaustive()
    }
}

impl WebModuleMap {
    /// An empty map with no import map and no base URL.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, WebModuleState> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, WebModuleState> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Set the document's base URL, against which requests from classic
    /// scripts resolve.
    pub fn set_document_base(&self, url: &str) {
        self.write().document_base = Url::parse(strip_inline_marker(url)).ok();
    }

    /// Register a `<script type="importmap">`, merging it into any map the
    /// document already has. Returns the warnings for entries it ignored.
    ///
    /// # Errors
    /// The text is not a valid import map; the page reports it to its global.
    pub fn register_import_map(&self, json: &str, base_url: &str) -> Result<Vec<String>, String> {
        let (map, warnings) = ImportMap::parse(json, strip_inline_marker(base_url))?;
        Arc::make_mut(&mut self.write().import_map).merge(map);
        Ok(warnings)
    }

    /// The module map key of the `ordinal`th inline module script of a
    /// document whose base URL is `base_url`.
    #[must_use]
    pub fn inline_url(base_url: &str, ordinal: u64) -> String {
        let base = match Url::parse(base_url) {
            Ok(mut url) => {
                url.set_fragment(None);
                url.to_string()
            }
            Err(_) => base_url.to_owned(),
        };
        format!("{base}#{INLINE_MODULE_MARKER}{ordinal}")
    }

    /// Resolve `specifier` as requested by the module at `referrer`, or by
    /// the document when there is no module behind the request.
    ///
    /// # Errors
    /// The specifier is bare and unmapped, blocked by the import map, or the
    /// referrer has no usable base URL.
    pub fn resolve(
        &self,
        specifier: &str,
        referrer: Option<&str>,
    ) -> Result<String, ImportMapResolveError> {
        let state = self.read();
        let base = referrer
            .and_then(|referrer| Url::parse(strip_inline_marker(referrer)).ok())
            .or_else(|| state.document_base.clone())
            .ok_or_else(|| ImportMapResolveError {
                message: format!("cannot resolve \"{specifier}\": the document has no base URL"),
            })?;
        state
            .import_map
            .resolve(specifier, &base)
            .map(|url| url.to_string())
    }

    /// Record the result of fetching `request_url`. A second delivery for the
    /// same URL replaces nothing: the first response is the module.
    pub fn deliver(&self, request_url: &str, response: Result<WebModuleSource, String>) {
        self.deliver_cached(request_url, response, None);
    }

    /// [`Self::deliver`] with the code cache an earlier load produced for
    /// the same response (`Runtime::web_module_code_caches`). The module is then
    /// neither parsed nor compiled, provided the bytes match this engine
    /// build, the module text and its URL; otherwise they are ignored.
    pub fn deliver_cached(
        &self,
        request_url: &str,
        response: Result<WebModuleSource, String>,
        code_cache: Option<Vec<u8>>,
    ) {
        let mut state = self.write();
        if matches!(
            state.slots.get(request_url),
            Some(Slot::Delivered(_) | Slot::Failed(_))
        ) {
            return;
        }
        let slot = match response {
            Ok(source) => Slot::Delivered(Box::new(Delivered {
                source,
                scan: None,
                code_cache,
            })),
            Err(message) => Slot::Failed(message),
        };
        state.slots.insert(request_url.to_owned(), slot);
    }

    /// Parse and compile `response`, unless `code_cache` holds its compiled
    /// form, which is then decoded and verified instead. Runs on any thread;
    /// the current map supplies discovery URLs. A later merge refreshes
    /// those URLs before the next walk or graph handoff.
    #[must_use]
    pub fn prepare(
        &self,
        response: WebModuleSource,
        code_cache: Option<Vec<u8>>,
    ) -> PreparedWebModule {
        let import_map = self.read().import_map.clone();
        PreparedWebModule {
            scan: scan_response(&response, code_cache, &import_map),
            source: response,
        }
    }

    /// [`Self::deliver`] of a response [`Self::prepare`] already parsed and
    /// compiled, or read back from its code cache.
    pub fn deliver_prepared(&self, request_url: &str, prepared: PreparedWebModule) {
        let mut guard = self.write();
        let state = &mut *guard;
        if matches!(
            state.slots.get(request_url),
            Some(Slot::Delivered(_) | Slot::Failed(_))
        ) {
            return;
        }
        let PreparedWebModule { source, scan } = prepared;
        let mut delivered = Box::new(Delivered {
            source,
            scan: None,
            code_cache: None,
        });
        delivered.install(
            scan,
            request_url,
            &mut state.parses,
            state.produce_code_caches,
            &mut state.fresh_code_caches,
            &mut state.kept_urls,
        );
        state
            .slots
            .insert(request_url.to_owned(), Slot::Delivered(delivered));
    }

    /// Encode the compile of every module delivered without a usable code
    /// cache from now on, for `Runtime::web_module_code_caches`.
    pub fn produce_code_caches(&self) {
        self.write().produce_code_caches = true;
    }

    /// The code caches encoded since the last call, for
    /// `Runtime::web_module_code_caches` to hand the embedder.
    #[must_use]
    pub(crate) fn take_code_caches(&self) -> Vec<WebModuleCodeCache> {
        std::mem::take(&mut self.write().fresh_code_caches)
    }

    /// Every module whose first-call bodies are kept: the URL it compiled
    /// as and the one it was requested as.
    pub(crate) fn kept_urls(&self) -> Vec<(String, String)> {
        self.read().kept_urls.clone()
    }

    /// Whether `url` was delivered, successfully or not.
    #[must_use]
    pub fn is_settled(&self, url: &str) -> bool {
        matches!(
            self.read().slots.get(url),
            Some(Slot::Delivered(_) | Slot::Failed(_))
        )
    }

    /// The delivered source for `request_url`, if any.
    #[must_use]
    pub fn source(&self, request_url: &str) -> Option<WebModuleSource> {
        match self.read().slots.get(request_url)? {
            Slot::Delivered(delivered) => Some(delivered.source.clone()),
            Slot::Requested | Slot::Failed(_) => None,
        }
    }

    /// The failure recorded for `request_url`, if its fetch failed.
    #[must_use]
    pub fn failure(&self, request_url: &str) -> Option<String> {
        match self.read().slots.get(request_url)? {
            Slot::Failed(message) => Some(message.clone()),
            Slot::Requested | Slot::Delivered(_) => None,
        }
    }

    /// Walk the static graph rooted at `entry_url` over what was delivered.
    ///
    /// An entry that was never delivered is itself the first fetch.
    ///
    /// # Errors
    /// The first failed fetch, unparsable module or unresolvable specifier
    /// the walk meets. The graph cannot run; the embedder reports it.
    pub fn graph_status(&self, entry_url: &str) -> Result<WebModuleGraph, WebModuleError> {
        self.walk(entry_url, true)
    }

    /// Whether the graph rooted at `entry_url` is complete, without asking
    /// for anything: a missing module is pending but stays unrequested, so
    /// the next [`Self::graph_status`] still reports it.
    ///
    /// # Errors
    /// As [`Self::graph_status`].
    pub fn peek_graph(&self, entry_url: &str) -> Result<WebModuleGraph, WebModuleError> {
        self.walk(entry_url, false)
    }

    /// How many times a delivered module source was parsed, by the walks
    /// that discover graphs and by the graphs that run them.
    #[must_use]
    pub fn parses(&self) -> u64 {
        self.read().parses
    }

    pub(crate) fn note_parse(&self) {
        self.write().parses += 1;
    }

    /// Hand off the fragment once, sharing one snapshot of the static
    /// requests even if an earlier graph already consumed the fragment.
    pub(crate) fn take_scan(&self, final_url: &str, text: &str) -> Option<WebModuleScan> {
        let mut guard = self.write();
        let state = &mut *guard;
        let delivered = match state.slots.get_mut(final_url) {
            Some(Slot::Delivered(delivered)) if delivered.source.final_url == final_url => {
                delivered
            }
            // A redirect keys the slot by the URL that was requested.
            _ => state.slots.values_mut().find_map(|slot| match slot {
                Slot::Delivered(delivered) if delivered.source.final_url == final_url => {
                    Some(delivered)
                }
                Slot::Requested | Slot::Delivered(_) | Slot::Failed(_) => None,
            })?,
        };
        if delivered.source.text != text {
            return None;
        }
        let scan = delivered.scan.as_mut()?.as_mut().ok()?;
        scan.refresh(final_url, &state.import_map);
        Some(WebModuleScan {
            imports: Arc::clone(&scan.imports),
            compiled: match &mut scan.compiled {
                Ok(ready) => Ok(ready.take()),
                Err(error) => Err(error.clone()),
            },
        })
    }

    fn walk(&self, entry_url: &str, request: bool) -> Result<WebModuleGraph, WebModuleError> {
        let mut guard = self.write();
        let state = &mut *guard;
        let mut fetch = Vec::new();
        let mut pending = false;
        let mut visited: HashSet<String> = HashSet::new();
        let mut stack = vec![entry_url.to_owned()];
        while let Some(url) = stack.pop() {
            if crate::module_loader::is_data_url(&url) || !visited.insert(url.clone()) {
                continue;
            }
            let delivered = match state.slots.get_mut(&url) {
                None => {
                    if request {
                        state.slots.insert(url.clone(), Slot::Requested);
                        fetch.push(url);
                    }
                    pending = true;
                    continue;
                }
                Some(Slot::Requested) => {
                    pending = true;
                    continue;
                }
                Some(Slot::Failed(message)) => {
                    return Err(WebModuleError::Fetch {
                        url,
                        message: message.clone(),
                    });
                }
                Some(Slot::Delivered(delivered)) => delivered,
            };
            if delivered.scan.is_none() {
                let scan = scan_response(
                    &delivered.source,
                    delivered.code_cache.take(),
                    &state.import_map,
                );
                delivered.install(
                    scan,
                    &url,
                    &mut state.parses,
                    state.produce_code_caches,
                    &mut state.fresh_code_caches,
                    &mut state.kept_urls,
                );
            }
            let final_url = &delivered.source.final_url;
            let scan = delivered
                .scan
                .as_mut()
                .expect("scanned above")
                .as_mut()
                .map_err(|message| WebModuleError::Parse {
                    url: final_url.clone(),
                    message: message.clone(),
                })?;
            scan.refresh(final_url, &state.import_map);
            for target in scan.imports.targets.values() {
                let target = target.as_ref().map_err(|error| WebModuleError::Resolve {
                    referrer: final_url.clone(),
                    message: error.message.clone(),
                })?;
                stack.push(target.clone());
            }
        }
        if pending {
            Ok(WebModuleGraph::Pending { fetch })
        } else {
            Ok(WebModuleGraph::Ready)
        }
    }
}

/// Off-thread preparation and synchronous walks use the same cache and
/// parser. If lowering cannot proceed, the walk still needs the static
/// specifiers. The graph reports the actual resolution or compiler error.
fn scan_response(
    source: &WebModuleSource,
    bytes: Option<Vec<u8>>,
    import_map: &Arc<ImportMap>,
) -> Result<WebModuleScan, String> {
    let url = &source.final_url;
    if let Some(bytes) = bytes
        && let Some((compiled, kept)) =
            crate::module_graph::decode_web_module_cache(&bytes, &source.text, url)
    {
        let edges = compiled
            .bytecode
            .module_resolutions
            .first()
            .map_or(&[][..], |group| group.edges.as_slice());
        return Ok(WebModuleScan {
            imports: WebImports::new(edges, url, import_map),
            compiled: Ok(Some((compiled, Some(kept)))),
        });
    }
    with_file(&source.text, SourceKind::JavaScript, false, |file| {
        let analysis = file.module()?;
        let imports = WebImports::new(analysis.requests(), url, import_map);
        let compiled = analysis
            .compile(url, crate::LAZY_FUNCTIONS)
            .map(|module| Some((module, None)));
        Ok(WebModuleScan { imports, compiled })
    })
    .and_then(|(result, _)| result)
    .map_err(|error| error.to_string())
}

impl Delivered {
    fn install(
        &mut self,
        scan: Result<WebModuleScan, String>,
        request_url: &str,
        parses: &mut u64,
        produce: bool,
        fresh: &mut Vec<WebModuleCodeCache>,
        urls: &mut Vec<(String, String)>,
    ) {
        let result = self.scan.insert(scan);
        let Some(Ok(Some((compiled, kept)))) = result.as_mut().ok().map(|scan| &mut scan.compiled)
        else {
            *parses += 1;
            return;
        };
        let url = &self.source.final_url;
        if kept.is_none() {
            *parses += 1;
            if !produce {
                return;
            }
            let Some(bytes) =
                crate::module_graph::encode_web_module_cache(&self.source.text, url, compiled)
            else {
                return;
            };
            let script = KeptScript::new(bytes);
            fresh.push(WebModuleCodeCache {
                request_url: request_url.to_owned(),
                bytes: script.encode(),
            });
            *kept = Some(script);
        }
        urls.push((url.clone(), request_url.to_owned()));
    }
}

/// `url` without the inline-module marker fragment, if it carries one.
#[must_use]
pub fn strip_inline_marker(url: &str) -> &str {
    match url.rfind(INLINE_MODULE_MARKER) {
        Some(at) if at > 0 && url.as_bytes()[at - 1] == b'#' => &url[..at - 1],
        _ => url,
    }
}
