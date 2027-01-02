//! Resolve one compiled fragment and schedule its dependencies.
//!
//! # Contents
//! - Local, page and hosted sources enter the ready queues immediately.
//! - [RemoteImport] identifies the exact edges waiting on an HTTP response.
//! - Pending preloads are promoted on the first required static path.
//!
//! # Invariants
//! - Only the loader resolves and authorizes specifiers, including data files.
//! - Source order puts static requests before speculative dynamic imports.
//! - Commit dependencies only after all requests of the fragment resolve.
//! - A redirect changes only the referring edge slots. Typed data has its
//!   own module identity even when sharing the same response bytes.
//!
//! # See also
//! - [super::prepare] supplies the remote responses between compiler jobs.

use super::{GraphError, ModuleGraphBuilder, PendingSource, duration_ns};
use crate::data_modules::DataFormat;
use crate::module_loader::{LoaderError, ModuleLoader, ResolvedSource};
use crate::web_modules::WebImports;
use indexmap::IndexMap;
use otter_bytecode::{ModuleRequestKind, ModuleResolution};
use otter_syntax::SourceKind;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// One fragment stages its dependencies until every request resolves.
/// Only a remote redirect can change a recorded target after that point.
enum Dependency {
    Ready(PendingSource),
    Remote {
        base: String,
        format: Option<DataFormat>,
        sites: Vec<usize>,
    },
}

pub(super) struct RemoteImport {
    owner: String,
    sites: Vec<usize>,
    data: Option<(String, DataFormat)>,
    optional: bool,
}

impl PendingSource {
    fn data(
        loader: &ModuleLoader,
        base: &str,
        target: &str,
        format: DataFormat,
        raw: &[u8],
    ) -> Result<Self, GraphError> {
        let shim = crate::data_modules::data_module_source(format, raw).map_err(|error| {
            LoaderError::Load {
                url: base.to_owned(),
                message: error.message,
            }
        })?;
        Ok(Self {
            kind: SourceKind::JavaScript,
            text: crate::module_loader::admit_source(loader.resource_account(), target, shim)?,
        })
    }
}

impl ModuleGraphBuilder {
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

    fn resolve(
        &mut self,
        loader: &ModuleLoader,
        specifier: &str,
        url: &str,
        imports: Option<&WebImports>,
    ) -> Result<String, LoaderError> {
        if let Some(target) = imports.and_then(|web| web.get(specifier)) {
            return target
                .as_ref()
                .cloned()
                .map_err(|error| LoaderError::Resolve {
                    specifier: specifier.to_string(),
                    referrer: url.to_string(),
                    message: error.message.clone(),
                });
        }
        let referrer = Some(url);
        if self.timings.is_none() {
            return loader.resolve(specifier, referrer);
        }
        let started = Instant::now();
        let result = loader.resolve(specifier, referrer);
        self.add_resolve_time(started.elapsed());
        result
    }

    fn load_resolved(
        &mut self,
        loader: &ModuleLoader,
        url: String,
    ) -> Result<crate::module_loader::ResolvedSource, LoaderError> {
        if self.timings.is_none() {
            return loader.load_resolved(url);
        }
        let started = Instant::now();
        let result = loader.load_resolved(url);
        self.add_load_time(started.elapsed());
        result
    }

    /// Read a data file's bytes, whose encoding is the format's business
    /// rather than the loader's.
    fn read_data_file(&mut self, loader: &ModuleLoader, url: &str) -> Result<Vec<u8>, LoaderError> {
        if crate::module_loader::is_http_url(url) || loader.web_modules().is_some() {
            return loader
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

    /// Resolve in place, once per specifier and type even across phases.
    /// Borrowed keys live only until this module's targets are complete.
    pub(super) fn resolve_requests(
        &mut self,
        loader: &ModuleLoader,
        url: &str,
        requests: &mut [ModuleResolution],
        imports: Option<&WebImports>,
        optional_dynamic: bool,
    ) -> Result<(), GraphError> {
        use std::collections::hash_map::Entry;
        let mut queued = IndexMap::new();
        let mut seen: HashMap<(&str, Option<&str>), Option<&str>> = HashMap::new();
        for (index, edge) in requests.iter_mut().enumerate() {
            let key = (edge.specifier.as_ref(), edge.attr_type.as_deref());
            match seen.entry(key) {
                Entry::Vacant(slot) => {
                    edge.target = self.resolve_request(
                        loader,
                        url,
                        edge,
                        imports,
                        optional_dynamic,
                        &mut queued,
                    )?;
                    slot.insert(edge.target.as_deref());
                }
                Entry::Occupied(slot) => edge.target = slot.get().map(str::to_owned),
            }
            if self.cancellation.is_some()
                && edge.attr_type.is_none()
                && let Some(target) = edge.target.as_deref()
                && let Some((Dependency::Remote { sites, .. }, _)) = queued.get_mut(target)
            {
                sites.push(index);
            }
        }
        // A failed speculative source must not publish any dependencies.
        for (target, (source, optional)) in queued {
            match source {
                Dependency::Ready(source) => self.enqueue(target, source, optional),
                Dependency::Remote {
                    base,
                    format,
                    sites,
                } => {
                    self.remote.entry(base).or_default().push(RemoteImport {
                        owner: url.to_owned(),
                        sites,
                        data: format.map(|format| (target, format)),
                        optional,
                    });
                }
            }
        }
        Ok(())
    }

    fn enqueue(&mut self, url: String, source: PendingSource, optional: bool) {
        if optional {
            self.preloads.insert(url, source);
        } else {
            self.required.insert(url, source);
        }
    }

    /// Only the async driver can supply network bytes. Page responses
    /// always come from the embedder's module map.
    fn needs_fetch(&self, loader: &ModuleLoader, target: &str) -> bool {
        self.cancellation.is_some()
            && loader.web_modules().is_none()
            && crate::module_loader::is_http_url(target)
    }

    /// Complete one authorized request. Only recorded sites of a redirect
    /// need a new target. No fragment is parsed, resolved or replayed here.
    pub(super) fn deliver(
        &mut self,
        loader: &ModuleLoader,
        requested: String,
        source: ResolvedSource,
    ) -> Result<(), GraphError> {
        let uses = self
            .remote
            .swap_remove(&requested)
            .expect("pending HTTP request");
        for usage in uses {
            let optional = usage.optional;
            if let Some((target, format)) = usage.data {
                if !self.discovered(&target, optional) {
                    match PendingSource::data(
                        loader,
                        &requested,
                        &target,
                        format,
                        source.text.as_bytes(),
                    ) {
                        Ok(data) => self.enqueue(target, data, optional),
                        Err(error)
                            if optional
                                && !matches!(
                                    error,
                                    GraphError::Loader(LoaderError::Resource { .. })
                                ) =>
                        {
                            self.insert_dynamic_failure_node(loader, target, &error)?;
                        }
                        Err(error) => return Err(error),
                    }
                }
                continue;
            }
            if requested != source.url {
                let owner = self
                    .nodes
                    .get_mut(&usage.owner)
                    .expect("committed importing fragment");
                let edges = &mut owner.bytecode.module_resolutions[0].edges;
                for site in usage.sites {
                    edges[site].target = Some(source.url.clone());
                }
            }
            if !self.discovered(&source.url, optional) {
                self.enqueue(
                    source.url.clone(),
                    PendingSource {
                        kind: source.kind,
                        text: source.text.clone(),
                    },
                    optional,
                );
            }
        }
        Ok(())
    }

    fn resolve_request(
        &mut self,
        loader: &ModuleLoader,
        url: &str,
        request: &ModuleResolution,
        imports: Option<&WebImports>,
        optional_dynamic: bool,
        queued: &mut IndexMap<String, (Dependency, bool)>,
    ) -> Result<Option<String>, GraphError> {
        let is_web = loader.web_modules().is_some();
        let dynamic = request.kind == ModuleRequestKind::Dynamic;
        if dynamic && (is_web || !dynamic_literal_should_preload(&request.specifier)) {
            return Ok(None);
        }
        self.check_interrupted()?;
        let optional = optional_dynamic || dynamic;
        let format = request
            .attr_type
            .as_deref()
            .map(|kind| {
                DataFormat::from_attribute(kind).ok_or_else(|| LoaderError::Load {
                    url: url.to_owned(),
                    message: format!(
                        "unsupported import attribute type {kind:?} for '{}'",
                        request.specifier
                    ),
                })
            })
            .transpose()?;
        // Attributes select a decoder. The loader still owns path resolution,
        // including extensionless files and capability checks.
        let base = match self.resolve(loader, &request.specifier, url, imports) {
            Ok(target) => target,
            Err(
                LoaderError::Resolve { .. }
                | LoaderError::UnknownBuiltin { .. }
                | LoaderError::PackageNotFound { .. },
            ) if dynamic => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let mut target = match request.attr_type.as_deref() {
            Some(kind) => format!("{base}{MODULE_TYPE_MARKER}{kind}"),
            None => base.clone(),
        };
        if target == url || queued.contains_key(&target) || self.discovered(&target, optional) {
            return Ok(Some(target));
        }
        let source = if self.needs_fetch(loader, &base) {
            Dependency::Remote {
                base,
                format,
                sites: Vec::new(),
            }
        } else if let Some(format) = format {
            let raw = self.read_data_file(loader, &base)?;
            Dependency::Ready(PendingSource::data(loader, &base, &target, format, &raw)?)
        } else {
            let loaded = self.load_resolved(loader, base)?;
            // The page map can supply a final URL for a redirected response.
            if target != loaded.url {
                target = loaded.url;
                if target == url
                    || queued.contains_key(&target)
                    || self.discovered(&target, optional)
                {
                    return Ok(Some(target));
                }
            }
            Dependency::Ready(PendingSource {
                kind: loaded.kind,
                text: loaded.text,
            })
        };
        queued.insert(target.clone(), (source, optional));
        Ok(Some(target))
    }
}

/// Module-map key prefix distinguishing a `with { type: "…" }` variant of a
/// URL from its JavaScript-module variant, and one type from another.
/// Stripped nowhere — the synthesised node carries its full shim source, so
/// the marker URL is never read from disk.
const MODULE_TYPE_MARKER: &str = "#otter-module-type=";

fn dynamic_literal_should_preload(specifier: &str) -> bool {
    specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier.starts_with('/')
        || specifier.starts_with("file://")
        || specifier.starts_with("http://")
        || specifier.starts_with("https://")
}
