//! Drive one module graph across blocking compilation and async network I/O.
//!
//! # Contents
//! - [ModulePreparation] owns the provider and the admitted response cache.
//! - Graph preparation consumes the exact edges emitted during compilation.
//!
//! # Invariants
//! - No AST, compiler input lease, lock or blocking worker survives a fetch.
//! - The graph alone chooses static dependencies and speculative preloads.
//! - Redirects require authorization before another hop and on cache reuse.
//! - A cancelled provider response must never populate the response cache.
//!
//! # See also
//! - [super::ModuleGraphBuilder] owns the queues and links completed fragments.
//! - [crate::RuntimeHandle] submits linked programs to the isolate.

use super::{GraphError, LinkedProgram, source_graph};
use crate::event_loop::TokioEventLoop;
use crate::module_loader::{
    LoaderError, ModuleLoadCancellation, ModuleLoader, RemoteModuleError, RemoteModuleProvider,
    RemoteModuleRequest, RemoteModuleResponse, ResolvedSource,
};
use crate::{ResourceAccount, RuntimeConfig, RuntimeModuleLoaderState, SourceInput};
use indexmap::IndexMap;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub(crate) struct ModulePreparation {
    loader: RuntimeModuleLoaderState,
    hosted_modules: Vec<crate::HostedModule>,
    capabilities: crate::CapabilitySet,
    hooks: crate::RuntimeHooks,
    capability_evaluator: crate::RuntimeCapabilityEvaluator,
    remote_provider: Option<Arc<dyn RemoteModuleProvider>>,
    remote_cache: RwLock<HashMap<String, ResolvedSource>>,
    /// Ledger remote providers charge while streaming module bodies.
    resource_account: ResourceAccount,
}

struct CancelModuleLoadOnDrop(Option<ModuleLoadCancellation>);

impl CancelModuleLoadOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for CancelModuleLoadOnDrop {
    fn drop(&mut self) {
        if let Some(cancellation) = &self.0 {
            cancellation.cancel();
        }
    }
}

impl ModulePreparation {
    const MAX_REMOTE_REDIRECTS: usize = 10;

    pub(crate) fn new(config: &RuntimeConfig, event_loop: &TokioEventLoop) -> Arc<Self> {
        let remote_provider = config
            .remote_module_provider
            .clone()
            .or_else(|| event_loop.remote_module_provider());
        Arc::new(Self {
            loader: RuntimeModuleLoaderState::new(config.loader.clone(), config.expose_internals),
            hosted_modules: config.hosted_modules.clone(),
            capabilities: config.capabilities.clone(),
            hooks: config.hooks.clone(),
            capability_evaluator: crate::RuntimeCapabilityEvaluator::from_refs(
                &config.capabilities,
                &config.hooks,
            ),
            remote_provider,
            remote_cache: RwLock::default(),
            resource_account: config.resource_account.clone(),
        })
    }

    fn loader_for_entry(&self, entry: &Path) -> ModuleLoader {
        self.loader.for_entry(
            entry,
            &self.hosted_modules,
            &self.capabilities,
            &self.hooks,
            &self.resource_account,
        )
    }

    pub(crate) async fn prepare_source(
        &self,
        source: SourceInput,
        url: String,
        cancellation: ModuleLoadCancellation,
    ) -> Result<LinkedProgram, GraphError> {
        let loader = self.loader_for_entry(Path::new("."));
        let entry = loader.admit_entry(url, source)?;
        self.prepare_entry(loader, entry, cancellation).await
    }

    pub(crate) async fn prepare_path(
        &self,
        entry: PathBuf,
        cancellation: ModuleLoadCancellation,
    ) -> Result<LinkedProgram, GraphError> {
        let loader = self.loader_for_entry(&entry);
        let (loader, source) = tokio::task::spawn_blocking(move || {
            let source = loader.load(&entry.to_string_lossy(), None)?;
            Ok::<_, LoaderError>((loader, source))
        })
        .await
        .map_err(module_prepare_join_error)??;
        self.prepare_entry(loader, source, cancellation).await
    }

    pub(crate) async fn prepare_remote_entry(
        &self,
        target_url: String,
        data: Option<(String, crate::data_modules::DataFormat)>,
        cancellation: ModuleLoadCancellation,
    ) -> Result<LinkedProgram, GraphError> {
        let (_, entry) = self
            .fetch_pending(std::iter::once(&target_url), &cancellation)
            .await?
            .pop()
            .expect("one remote entry");
        let loader = self.loader_for_entry(Path::new("."));
        if let Some((target, format)) = data {
            // A decoded data module has no requests. Decode and compile
            // within one blocking job, using the typed key of the static edge.
            return tokio::task::spawn_blocking(move || {
                if cancellation.is_cancelled() {
                    return Err(GraphError::Interrupted);
                }
                let source = crate::module_loader::decode_data_module(
                    loader.resource_account(),
                    target,
                    format,
                    entry.text.as_bytes(),
                )?;
                let mut graph = source_graph(&loader, source)?;
                graph.cancellation = Some(cancellation);
                graph.build_with_timings(&loader).map(|(linked, _)| linked)
            })
            .await
            .map_err(module_prepare_join_error)?;
        }
        self.prepare_entry(loader, entry, cancellation).await
    }

    async fn prepare_entry(
        &self,
        mut loader: ModuleLoader,
        entry: ResolvedSource,
        cancellation: ModuleLoadCancellation,
    ) -> Result<LinkedProgram, GraphError> {
        let mut guard = CancelModuleLoadOnDrop(Some(cancellation.clone()));
        let mut graph = Box::new(source_graph(&loader, entry)?);
        graph.cancellation = Some(cancellation.clone());
        let mut delivered: Vec<(String, ResolvedSource)> = Vec::new();
        loop {
            let step = tokio::task::spawn_blocking(move || {
                for (requested, source) in delivered {
                    graph.check_interrupted()?;
                    graph.deliver(&loader, requested, source)?;
                }
                graph.drain(&loader)?;
                if graph.remote.is_empty() {
                    let (linked, _) = graph.link()?;
                    Ok::<_, GraphError>(ControlFlow::Break(linked))
                } else {
                    Ok(ControlFlow::Continue((loader, graph)))
                }
            })
            .await
            .map_err(module_prepare_join_error)??;
            match step {
                ControlFlow::Break(linked) => {
                    guard.disarm();
                    return Ok(linked);
                }
                ControlFlow::Continue(next) => (loader, graph) = next,
            }
            delivered = self
                .fetch_pending(graph.remote.keys(), &cancellation)
                .await?;
        }
    }

    /// Group each redirect hop by URL, preserving all original consumers.
    /// Two independently authorized aliases can share the final request.
    async fn fetch_pending<'a>(
        &self,
        urls: impl ExactSizeIterator<Item = &'a String>,
        cancellation: &ModuleLoadCancellation,
    ) -> Result<Vec<(String, ResolvedSource)>, GraphError> {
        let mut output = Vec::with_capacity(urls.len());
        let mut pending = IndexMap::<String, Vec<usize>>::new();
        for url in urls {
            pending.entry(url.clone()).or_default().push(output.len());
            output.push((url.clone(), None));
        }
        let mut aliases = Vec::new();
        for depth in 0..=Self::MAX_REMOTE_REDIRECTS {
            if pending.is_empty() {
                break;
            }
            let mut tasks = tokio::task::JoinSet::new();
            let mut batch = std::mem::take(&mut pending).into_iter();
            loop {
                if cancellation.is_cancelled() {
                    return Err(GraphError::Interrupted);
                }
                while tasks.len() < 8 {
                    let Some((url, consumers)) = batch.next() else {
                        break;
                    };
                    if let Some(source) = self.cached_remote_source(&url)? {
                        for index in consumers {
                            output[index].1 = Some(source.clone());
                        }
                        continue;
                    }
                    let provider = self.remote_provider.clone().ok_or_else(|| {
                        GraphError::Loader(LoaderError::Load {
                            url: url.clone(),
                            message:
                                "remote module loading requires a host provider or the http feature"
                                    .into(),
                        })
                    })?;
                    let request = RemoteModuleRequest {
                        url: url.clone(),
                        account: self.resource_account.clone(),
                        cancellation: cancellation.clone(),
                    };
                    tasks.spawn(async move { (url, consumers, provider.fetch(request).await) });
                }
                let Some(result) = tasks.join_next().await else {
                    break;
                };
                let (url, consumers, response) = result.map_err(module_prepare_join_error)?;
                if cancellation.is_cancelled() {
                    return Err(GraphError::Interrupted);
                }
                match response.map_err(|error| provider_error(&url, error))? {
                    RemoteModuleResponse::Source {
                        source,
                        content_type,
                    } => {
                        let resolved = ResolvedSource {
                            kind: otter_syntax::remote_source_kind(content_type.as_deref(), &url),
                            url: url.clone(),
                            text: source,
                            jsx: None,
                        };
                        self.remote_cache
                            .write()
                            .map_err(|_| remote_cache_error(&url))?
                            .insert(url, resolved.clone());
                        for index in consumers {
                            output[index].1 = Some(resolved.clone());
                        }
                    }
                    RemoteModuleResponse::Redirect { location } => {
                        let next = self.redirect(&url, &location, depth)?;
                        aliases.push((url, consumers[0]));
                        pending.entry(next).or_default().extend(consumers);
                    }
                }
            }
        }
        if !aliases.is_empty() {
            let mut cache = self
                .remote_cache
                .write()
                .map_err(|_| remote_cache_error(&aliases[0].0))?;
            for (url, index) in aliases {
                cache.insert(
                    url,
                    output[index]
                        .1
                        .as_ref()
                        .expect("completed redirect")
                        .clone(),
                );
            }
        }
        Ok(output
            .into_iter()
            .map(|(url, source)| (url, source.expect("completed request")))
            .collect())
    }

    fn cached_remote_source(&self, url: &str) -> Result<Option<ResolvedSource>, GraphError> {
        let source = self
            .remote_cache
            .read()
            .map_err(|_| remote_cache_error(url))?
            .get(url)
            .cloned();
        let Some(source) = source else {
            return Ok(None);
        };
        if source.url != url {
            let initiator = url::Url::parse(url).map_err(|error| {
                GraphError::Loader(LoaderError::Load {
                    url: url.to_string(),
                    message: format!("invalid cached remote module URL: {error}"),
                })
            })?;
            let final_url = url::Url::parse(&source.url).map_err(|error| {
                GraphError::Loader(LoaderError::Load {
                    url: source.url.clone(),
                    message: format!("invalid cached remote module final URL: {error}"),
                })
            })?;
            if !self
                .capability_evaluator
                .check_network(&final_url, Some(&initiator))
            {
                return Err(remote_capability_error(final_url.as_str()));
            }
        }
        Ok(Some(source))
    }

    fn redirect(
        &self,
        current_url: &str,
        location: &str,
        depth: usize,
    ) -> Result<String, GraphError> {
        if depth == Self::MAX_REMOTE_REDIRECTS {
            return Err(GraphError::Loader(LoaderError::Load {
                url: current_url.to_owned(),
                message: format!(
                    "remote module exceeded {} redirects",
                    Self::MAX_REMOTE_REDIRECTS
                ),
            }));
        }
        let previous = url::Url::parse(current_url).map_err(|error| {
            GraphError::Loader(LoaderError::Load {
                url: current_url.to_owned(),
                message: format!("invalid remote module URL: {error}"),
            })
        })?;
        let next = previous.join(location).map_err(|error| {
            GraphError::Loader(LoaderError::Load {
                url: current_url.to_owned(),
                message: format!("invalid remote module redirect `{location}`: {error}"),
            })
        })?;
        if !crate::module_loader::is_http_url(next.as_str()) {
            return Err(GraphError::Loader(LoaderError::Load {
                url: next.to_string(),
                message: "remote module redirect must use http or https".to_string(),
            }));
        }
        if !self
            .capability_evaluator
            .check_network(&next, Some(&previous))
        {
            return Err(remote_capability_error(next.as_str()));
        }

        Ok(next.to_string())
    }
}

fn provider_error(url: &str, error: RemoteModuleError) -> GraphError {
    match error {
        RemoteModuleError::Cancelled => GraphError::Interrupted,
        RemoteModuleError::Resource { error } => {
            GraphError::Loader(LoaderError::Resource { error })
        }
        other => GraphError::Loader(LoaderError::Load {
            url: url.to_owned(),
            message: other.to_string(),
        }),
    }
}

fn remote_capability_error(target: &str) -> GraphError {
    let resource = url::Url::parse(target)
        .map(|url| crate::module_loader::network_resource(&url))
        .unwrap_or_else(|_| target.to_string());
    GraphError::Loader(LoaderError::CapabilityDenied {
        specifier: target.to_string(),
        capability: "net".to_string(),
        resource,
    })
}

fn module_prepare_join_error(error: tokio::task::JoinError) -> GraphError {
    GraphError::Loader(LoaderError::Load {
        url: "<module-prepare>".to_string(),
        message: error.to_string(),
    })
}

fn remote_cache_error(url: &str) -> GraphError {
    GraphError::Loader(LoaderError::Load {
        url: url.to_string(),
        message: "remote module cache poisoned".to_string(),
    })
}
