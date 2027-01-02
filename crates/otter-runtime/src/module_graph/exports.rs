//! Resolve and validate live module exports before bytecode relocation.
//!
//! # Contents
//! - [`link`] builds namespace tables and checks named requests against them.
//! - [`LinkedExports`] consumes pending host requests before VM publication.
//! - [Routes] sends each provider to the names that actually consume it.
//!
//! # Invariants
//! Direct declarations mask star exports regardless of discovery order.
//! Each binding can become ambiguous only once. Repeated offers of the same
//! source slot or host provider stop at the first converging path.
//! Binding and re-export indices name the same source-local request group.
//! Host names are unavailable until installation. The linker propagates
//! host identities, then installation enumerates each wildcard source once.
//!
//! # See also
//! - [ECMAScript module records](https://tc39.es/ecma262/#sec-source-text-module-records)
//! - [`super::LinkedProgram`]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use indexmap::IndexMap;
use otter_compiler::{CompiledExport, CompiledModule};
use otter_vm::{ModuleExports, NativeError, ResolvedBinding};

use super::GraphError;

/// Link result for one source. Only the resolved table crosses into the VM.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LinkedExports {
    /// Bindings known before host installation.
    #[serde(flatten)]
    pub resolved: ModuleExports,
    host_requests: BTreeMap<String, HostExportRequest>,
    /// Distinct hosts reachable via plain stars, including cycles and diamonds.
    host_stars: Vec<Arc<str>>,
}

/// A statically named export with possible providers outside the source graph.
/// A namespace omits an ambiguous star name. An explicit request must resolve.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct HostExportRequest {
    /// Host URL and name after following aliases. An empty list excludes a
    /// known source conflict from later wildcard expansion.
    providers: Vec<(Arc<str>, String)>,
    /// Whether a named import or re-export requires this binding.
    required: bool,
}

impl LinkedExports {
    /// Validate named requests on each import, including already published
    /// URLs. Only a new namespace needs to discover additional wildcard names.
    pub(crate) fn instantiate(
        self,
        scope: &mut otter_vm::NativeScope<'_, '_>,
        url: &str,
        host_names: &mut BTreeMap<Arc<str>, Vec<String>>,
    ) -> Result<Option<ModuleExports>, NativeError> {
        let mut table = self.resolved;
        let installed = scope.source_module_exports(url);
        let is_new = installed.is_none();
        if let Some(existing) = installed {
            // The first graph owns the closure. Never index that context
            // using a different revision's layout, even via a re-export.
            for (name, binding) in &table.bindings {
                if matches!(binding, ResolvedBinding::Slot { module, .. } if module.as_ref() == url)
                    && existing.bindings.get(name) != Some(binding)
                {
                    return Err(NativeError::SyntaxError {
                        name: "import",
                        reason: format!(
                            "export `{name}` conflicts with the installed module `{url}`"
                        ),
                    });
                }
            }
        } else if !self.host_stars.is_empty() {
            let mut extra = BTreeMap::new();
            for provider in self.host_stars {
                let names = match host_names.entry(provider.clone()) {
                    std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::btree_map::Entry::Vacant(e) => {
                        e.insert(scope.host_module_export_names(&provider)?)
                    }
                };
                for name in names {
                    if name == "default"
                        || table.bindings.contains_key(name)
                        || self.host_requests.contains_key(name)
                    {
                        continue;
                    }
                    // Each provider occurs once. A second offer is ambiguous.
                    extra
                        .entry(name.clone())
                        .and_modify(|slot| *slot = None)
                        .or_insert_with(|| Some(provider.clone()));
                }
            }
            for (name, provider) in extra {
                if let Some(module) = provider {
                    table
                        .bindings
                        .insert(name.clone(), ResolvedBinding::Host { module, name });
                }
            }
        }
        for (name, request) in self.host_requests {
            let mut matches = request.providers.into_iter().filter(|(provider, key)| {
                scope
                    .host_module_env(provider)
                    .is_some_and(|env| scope.has_own_string_property(env, key))
            });
            match (table.bindings.contains_key(&name), matches.next()) {
                (true, None) => continue,
                (false, Some((module, local))) if matches.next().is_none() => {
                    table.bindings.insert(
                        name,
                        ResolvedBinding::Host {
                            module,
                            name: local,
                        },
                    );
                }
                _ if request.required => {
                    return Err(NativeError::SyntaxError {
                        name: "import",
                        reason: format!("export `{name}` from `{url}` has no unique binding"),
                    });
                }
                _ => {
                    table.bindings.remove(&name);
                }
            }
        }
        Ok(is_new.then_some(table))
    }
}

/// A module's ordinal is stable until publication. Forward edges are only
/// needed to ask a host about a particular name. Providers travel backwards.
#[derive(Default)]
struct Routes<'a> {
    names: HashMap<&'a str, Export<'a>>,
    consumers: Vec<usize>,
    stars: Vec<usize>,
    host: bool,
    host_stars: BTreeSet<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider<'a> {
    Slot(usize, u16),
    Namespace(usize, bool),
    Conflict,
    Host(usize, &'a str),
}

/// One entry for each declared, requested or forwarded name. A provisional
/// host candidate cannot settle a conflict between two source declarations.
#[derive(Default)]
struct Export<'a> {
    direct: bool,
    required: bool,
    probed: bool,
    aliases: Vec<(usize, &'a str)>,
    source: Option<Provider<'a>>,
    hosts: BTreeSet<(usize, &'a str)>,
}

impl<'a> Export<'a> {
    /// A changed answer is the only reason to notify consumers.
    fn insert(&mut self, provider: Provider<'a>) -> Option<Provider<'a>> {
        if let Provider::Host(url, name) = provider {
            return self.hosts.insert((url, name)).then_some(provider);
        }
        let next = match self.source {
            None => provider,
            Some(Provider::Conflict) => return None,
            Some(old) if old == provider => return None,
            Some(_) => Provider::Conflict,
        };
        self.source = Some(next);
        Some(next)
    }
}

struct Request<'a> {
    owner: usize,
    specifier: &'a str,
    target: usize,
    name: &'a str,
    kind: &'static str,
}

#[derive(Default)]
struct Linker<'a> {
    routes: IndexMap<&'a str, Routes<'a>>,
    requests: Vec<Request<'a>>,
    pending: Vec<(usize, &'a str, Provider<'a>)>,
    hosts: Vec<(usize, usize)>,
}

pub(super) fn link(
    nodes: &BTreeMap<String, Option<CompiledModule>>,
) -> Result<BTreeMap<String, LinkedExports>, GraphError> {
    let mut linker = Linker::default();
    linker.routes.reserve(nodes.len());
    for (url, node) in nodes {
        linker.record(url, node.as_ref())?;
    }
    linker.propagate();
    linker.finish()
}

impl<'a> Linker<'a> {
    fn id(&mut self, url: &'a str) -> usize {
        let entry = self.routes.entry(url);
        let id = entry.index();
        entry.or_default();
        id
    }

    fn record(&mut self, url: &'a str, node: Option<&'a CompiledModule>) -> Result<(), GraphError> {
        let owner = self.id(url);
        let Some(node) = node else {
            self.routes[owner].host = true;
            self.hosts.push((owner, owner));
            return Ok(());
        };
        let group = node.bytecode.module_resolutions.first();
        let edge = |index: u32| {
            group
                .and_then(|g| g.edges.get(index as usize))
                .and_then(|edge| Some((edge.specifier.as_ref(), edge.static_target()?)))
                .ok_or_else(|| {
                    GraphError::InvalidBytecode(format!("invalid request {index} in {url}"))
                })
        };
        if let Some(group) = group {
            for binding in group.bindings.iter() {
                if let Some(name) = binding.name.as_deref() {
                    let (specifier, (target, _)) = edge(binding.request)?;
                    let target = self.id(target);
                    self.requests.push(Request {
                        owner,
                        specifier,
                        target,
                        name,
                        kind: "import",
                    });
                }
            }
        }
        for export in &node.exports {
            let name = match export {
                CompiledExport::Local { name, slot } => {
                    self.pending
                        .push((owner, name, Provider::Slot(owner, *slot)));
                    name
                }
                CompiledExport::Forward {
                    name,
                    request,
                    imported,
                } => {
                    let (specifier, (target, _)) = edge(*request)?;
                    let target = self.id(target);
                    self.requests.push(Request {
                        owner,
                        specifier,
                        target,
                        name: imported,
                        kind: "re-export",
                    });
                    self.routes[target]
                        .names
                        .entry(imported)
                        .or_default()
                        .aliases
                        .push((owner, name));
                    name
                }
                CompiledExport::Namespace { name, request } => {
                    let (_, (target, deferred)) = edge(*request)?;
                    let target = self.id(target);
                    self.pending
                        .push((owner, name, Provider::Namespace(target, deferred)));
                    name
                }
                CompiledExport::Star { request } => {
                    let (_, (target, _)) = edge(*request)?;
                    let target = self.id(target);
                    self.routes[target].consumers.push(owner);
                    self.routes[owner].stars.push(target);
                    continue;
                }
            };
            self.routes[owner].names.entry(name).or_default().direct = true;
        }
        Ok(())
    }

    fn propagate(&mut self) {
        // Propagate each wildcard provider once per consumer. A named
        // re-export forwards only its alias, never the provider's whole set.
        while let Some((id, host)) = self.hosts.pop() {
            let route = &mut self.routes[id];
            if route.host_stars.insert(host) {
                self.hosts
                    .extend(route.consumers.iter().map(|&owner| (owner, host)));
            }
        }
        let mut probes = Vec::new();
        for request in &self.requests {
            if !self.routes[request.target].host_stars.is_empty() {
                probes.push((request.target, request.name));
            }
        }
        loop {
            while let Some((id, name)) = probes.pop() {
                let route = &mut self.routes[id];
                let entry = route.names.entry(name).or_default();
                if std::mem::replace(&mut entry.probed, true) {
                    continue;
                }
                if route.host {
                    self.pending.push((id, name, Provider::Host(id, name)));
                } else if name != "default" && !entry.direct {
                    for &source in &self.routes[id].stars {
                        if !self.routes[source].host_stars.is_empty() {
                            probes.push((source, name));
                        }
                    }
                }
            }
            let Some((id, name, provider)) = self.pending.pop() else {
                break;
            };
            let entry = self.routes[id].names.entry(name).or_default();
            let Some(change) = entry.insert(provider) else {
                continue;
            };
            self.pending.extend(
                entry
                    .aliases
                    .iter()
                    .map(|&(owner, alias)| (owner, alias, change)),
            );
            if name == "default" {
                continue;
            }
            for &owner in &self.routes[id].consumers {
                let consumer = &self.routes[owner];
                let destination = consumer.names.get(name);
                if destination.is_some_and(|entry| entry.direct) {
                    continue;
                }
                if !consumer.host_stars.is_empty() && !destination.is_some_and(|entry| entry.probed)
                {
                    probes.push((owner, name));
                }
                self.pending.push((owner, name, change));
            }
        }
    }

    fn finish(mut self) -> Result<BTreeMap<String, LinkedExports>, GraphError> {
        for Request {
            owner,
            specifier,
            target,
            name,
            kind,
        } in self.requests
        {
            let route = &mut self.routes[target];
            if route.host {
                continue;
            }
            if let Some(entry) = route.names.get_mut(name)
                && entry.source != Some(Provider::Conflict)
                && (entry.source.is_some() || !entry.hosts.is_empty())
            {
                entry.required = true;
                continue;
            }
            return Err(GraphError::Resolution {
                url: self
                    .routes
                    .get_index(owner)
                    .expect("recorded owner")
                    .0
                    .to_string(),
                message: format!(
                    "{kind} of `{name}` from `{specifier}` does not resolve to an exported binding"
                ),
            });
        }
        let urls: Vec<_> = self.routes.keys().copied().map(Arc::<str>::from).collect();
        Ok(self
            .routes
            .into_iter()
            .filter(|(_, route)| !route.host)
            .map(|(url, route)| (url.to_owned(), route.publish(&urls)))
            .collect())
    }
}

impl Routes<'_> {
    fn publish(self, urls: &[Arc<str>]) -> LinkedExports {
        let mut table = LinkedExports {
            resolved: ModuleExports::default(),
            host_stars: self
                .host_stars
                .into_iter()
                .map(|id| urls[id].clone())
                .collect(),
            host_requests: BTreeMap::new(),
        };
        for (name, entry) in self.names {
            let binding = match entry.source {
                Some(Provider::Conflict) => {
                    if !table.host_stars.is_empty() {
                        table.host_requests.insert(
                            name.to_owned(),
                            HostExportRequest {
                                providers: Vec::new(),
                                required: false,
                            },
                        );
                    }
                    continue;
                }
                Some(Provider::Slot(module, slot)) => Some(ResolvedBinding::Slot {
                    module: urls[module].clone(),
                    slot,
                }),
                Some(Provider::Namespace(module, deferred)) => Some(ResolvedBinding::Namespace {
                    module: urls[module].clone(),
                    deferred,
                }),
                Some(Provider::Host(..)) => unreachable!("host candidates remain provisional"),
                None => None,
            };
            if let Some(binding) = binding {
                table.resolved.bindings.insert(name.to_owned(), binding);
            }
            if !entry.hosts.is_empty() {
                table.host_requests.insert(
                    name.to_owned(),
                    HostExportRequest {
                        providers: entry
                            .hosts
                            .into_iter()
                            .map(|(id, local)| (urls[id].clone(), local.to_owned()))
                            .collect(),
                        required: entry.direct || entry.required,
                    },
                );
            }
        }
        table
    }
}
