//! Resolve and validate live module exports before bytecode relocation.
//!
//! # Contents
//! - [`link`] builds namespace tables and checks named requests against them.
//! - [`LinkedExports`] consumes pending host requests before VM publication.
//! - [`exported_names`] and [`resolve`] traverse star exports and aliases.
//!
//! # Invariants
//! A direct export shadows all stars. Each (module, name) is followed at
//! most once per lookup, even across cycles and converging re-export chains.
//! Binding and re-export indices name the same source-local request group.
//! Only the final table owns strings. Host exports are not enumerable here.
//!
//! # See also
//! - [ECMAScript module records](https://tc39.es/ecma262/#sec-source-text-module-records)
//! - [`super::LinkedProgram`]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use std::sync::Arc;

use otter_compiler::CompiledModule;
use otter_vm::{ModuleExports, NativeError, ResolvedBinding};

use super::GraphError;

/// Link result for one source. Only the resolved table crosses into the VM.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LinkedExports {
    /// Bindings known before host installation.
    #[serde(flatten)]
    pub resolved: ModuleExports,
    host_requests: BTreeMap<String, HostExportRequest>,
}

/// A statically named export with possible providers outside the source graph.
/// A namespace omits an ambiguous star name. An explicit request must resolve.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct HostExportRequest {
    /// Host URL and name after following any aliases.
    providers: Vec<(Arc<str>, String)>,
    /// Whether a named import or re-export requires this binding.
    required: bool,
}

impl LinkedExports {
    /// Check installed own properties without invoking getters. Only requested
    /// names need validation, including on a later import of an existing module.
    pub(crate) fn instantiate(
        self,
        scope: &mut otter_vm::NativeScope<'_, '_>,
        url: &str,
    ) -> Result<ModuleExports, NativeError> {
        let mut table = self.resolved;
        for (name, request) in self.host_requests {
            let mut matches = request.providers.into_iter().filter(|(provider, key)| {
                scope
                    .cached_host_module_env(provider)
                    .is_some_and(|env| scope.has_own_string_property(env, key))
            });
            match (table.bindings.contains_key(&name), matches.next()) {
                (true, None) => continue,
                (false, Some((module, local))) if matches.next().is_none() => {
                    table.bindings.insert(
                        name,
                        ResolvedBinding::Slot {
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
                    table
                        .bindings
                        .insert(name, ResolvedBinding::HostStar { module: None });
                }
            }
        }
        Ok(table)
    }
}

/// The only three destinations of a named export. Build this index once:
/// resolution no longer scans metadata for each name along every path.
#[derive(Clone, Copy)]
enum Binding<'a> {
    Local(&'a str),
    Forward(&'a str, &'a str),
    Namespace(&'a str, bool),
}

#[derive(Default)]
struct Exports<'a> {
    direct: HashMap<&'a str, Binding<'a>>,
    stars: Vec<&'a str>,
}

pub(super) fn link(
    nodes: &BTreeMap<String, CompiledModule>,
) -> Result<BTreeMap<String, LinkedExports>, GraphError> {
    let mut index = HashMap::with_capacity(nodes.len());
    let mut checks = Vec::new();
    for (url, node) in nodes {
        let meta = &node.metadata;
        if meta.source_url.is_empty() {
            continue;
        }
        let group = node.bytecode.module_resolutions.first();
        let request = |index: u32| {
            group
                .and_then(|g| g.edges.get(index as usize))
                .and_then(|edge| Some((edge.specifier.as_ref(), edge.static_target()?)))
                .ok_or_else(|| {
                    GraphError::InvalidBytecode(format!("invalid request {index} in {url}"))
                })
        };
        if let Some(group) = group {
            for binding in &group.bindings {
                if let Some(name) = binding.name.as_deref() {
                    let (spec, (target, _)) = request(binding.request)?;
                    checks.push((url, spec, target, name, "import"));
                }
            }
        }
        let mut exports = Exports::default();
        for export in &meta.exports {
            let target = export.from.map(request).transpose()?;
            let Some(name) = export.name.as_deref() else {
                if let Some((_, (target, _))) = target {
                    exports.stars.push(target);
                }
                continue;
            };
            let binding = if let Some((spec, (target, _))) = target {
                if let Some(local) = export.local.as_deref() {
                    checks.push((url, spec, target, local, "re-export"));
                    Binding::Forward(target, local)
                } else {
                    Binding::Namespace(target, false)
                }
            } else {
                let local = export.local.as_deref().unwrap_or(name);
                match group.and_then(|g| g.binding(local)) {
                    Some(binding) => {
                        let (_, (target, deferred)) = request(binding.request)?;
                        match binding.name.as_deref() {
                            Some(name) => Binding::Forward(target, name),
                            None => Binding::Namespace(target, deferred),
                        }
                    }
                    None => Binding::Local(local),
                }
            };
            exports.direct.insert(name, binding);
        }
        index.insert(Arc::<str>::from(url.as_str()), exports);
    }

    let mut tables = BTreeMap::new();
    for url in index.keys().map(Arc::as_ref) {
        let (names, has_host_star) = exported_names(&index, url);
        let mut table = LinkedExports {
            resolved: ModuleExports {
                bindings: BTreeMap::new(),
                has_host_star,
            },
            host_requests: BTreeMap::new(),
        };
        for name in names {
            resolve(&index, url, name, &mut table);
        }
        tables.insert(url.to_owned(), table);
    }
    for (url, spec, target, name, kind) in checks {
        let Some(table) = tables.get_mut(target) else {
            continue;
        };
        if !table.resolved.bindings.contains_key(name)
            && !table.host_requests.contains_key(name)
            && table.resolved.has_host_star
        {
            resolve(&index, target, name, table);
        }
        if let Some(request) = table.host_requests.get_mut(name) {
            request.required = true;
            continue;
        }
        if table.resolved.bindings.contains_key(name) {
            continue;
        }
        return Err(GraphError::Resolution {
            url: url.clone(),
            message: format!(
                "{kind} of `{name}` from `{spec}` does not resolve to an exported binding"
            ),
        });
    }
    Ok(tables)
}

/// GetExportedNames excludes default at every star edge.
fn exported_names<'a>(
    index: &HashMap<Arc<str>, Exports<'a>>,
    root: &'a str,
) -> (BTreeSet<&'a str>, bool) {
    let mut names = BTreeSet::new();
    let mut seen = HashSet::from([root]);
    let mut pending = vec![root];
    let mut open = false;
    while let Some(url) = pending.pop() {
        let Some(exports) = index.get(url) else {
            open = true;
            continue;
        };
        names.extend(
            exports
                .direct
                .keys()
                .copied()
                .filter(|name| url == root || *name != "default"),
        );
        for &target in &exports.stars {
            if seen.insert(target) {
                pending.push(target);
            }
        }
    }
    (names, open)
}

/// ResolveExport. Ambiguity compares the defining module and its local
/// binding. All aliases share that local's environment slot.
fn resolve<'a>(
    index: &HashMap<Arc<str>, Exports<'a>>,
    root: &'a str,
    requested: &'a str,
    table: &mut LinkedExports,
) {
    let mut hosts = Vec::new();
    let mut pending = vec![(root, requested)];
    let mut seen = HashSet::new();
    let mut found = None;
    while let Some((url, name)) = pending.pop() {
        if !seen.insert((url, name)) {
            continue;
        }
        let (module, local, deferred) = if let Some(exports) = index.get(url) {
            match exports.direct.get(name).copied() {
                Some(Binding::Local(local)) => (url, Some(local), false),
                Some(Binding::Forward(target, imported)) => {
                    pending.push((target, imported));
                    continue;
                }
                Some(Binding::Namespace(target, deferred)) => (target, None, deferred),
                None => {
                    if name != "default" {
                        pending.extend(exports.stars.iter().rev().map(|&target| (target, name)));
                    }
                    continue;
                }
            }
        } else {
            hosts.push((url, name));
            continue;
        };
        let key = (module, local, deferred);
        if let Some(previous) = found {
            if previous != key {
                return;
            }
        } else {
            found = Some(key);
        }
    }
    // Only the installer can establish whether a host actually exports
    // this name. A competing script slot remains provisional until then.
    if !hosts.is_empty() {
        table.host_requests.insert(
            requested.to_owned(),
            HostExportRequest {
                providers: hosts
                    .into_iter()
                    .map(|(url, name)| (Arc::from(url), name.to_owned()))
                    .collect(),
                required: index[root].direct.contains_key(requested),
            },
        );
    }
    let Some((module, local, deferred)) = found else {
        return;
    };
    // Re-exports of a source share its canonical URL allocation.
    let module = index
        .get_key_value(module)
        .map_or_else(|| Arc::from(module), |(url, _)| Arc::clone(url));
    let binding = if let Some(local) = local {
        ResolvedBinding::Slot {
            module,
            name: local.to_owned(),
        }
    } else {
        ResolvedBinding::Namespace { module, deferred }
    };
    table
        .resolved
        .bindings
        .insert(requested.to_owned(), binding);
}
