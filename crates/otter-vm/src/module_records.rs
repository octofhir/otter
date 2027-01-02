//! Cyclic Module Record evaluation state (§16.2.1.5).
//!
//! One [`ModuleRecordState`] per linked module URL, owned by the
//! realm from environment publication until reset or disposal.
//! Static evaluation, dynamic imports and deferred namespaces share the
//! same evaluation gate and completion.
//!
//! # Contents
//! - [`ModuleStatus`] — the spec's `[[Status]]` evaluation slice.
//! - [`ModuleRecordState`] — `[[Status]]` / `[[EvaluationError]]` /
//!   `[[TopLevelCapability]]`-shaped promise gate per module.
//! - Record accessors on [`Interpreter`].
//!
//! # Invariants
//! - Environment, namespaces, gate and error are GC roots, traced
//!   through their own cells in both the active and parked realms.
//! - A record with `evaluation_error` set is always `Evaluated`
//!   (§16.2.1.5 step 8: an abrupt completion transitions every module
//!   on the stack to `evaluated`).
//! - Host installers publish evaluated records shared by require and import.
//!   Only source modules own executable code, export tables and import metadata.
//! - The admitted chunk owns both the rebased initializer id and the index
//!   of its request group. All evaluation walks borrow edges from this pair.
//! - Records and module environments persist for the owning realm's lifetime,
//!   making evaluation idempotent across separate top-level entry graphs.
//!
//! # See also
//! - [`crate::module_ops`]
//! - <https://tc39.es/ecma262/#sec-cyclic-module-records>

#![forbid(unsafe_code)]

use crate::{Interpreter, Value, gc_trace::RootCell, promise::JsPromiseHandle};
use std::sync::Arc;

/// §16.2.1.4 `[[Status]]`, restricted to the evaluation phase the
/// interpreter drives (linking is done by the runtime's module graph
/// before execution starts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ModuleStatus {
    /// Linked, not yet started evaluating.
    #[default]
    New,
    /// Stable position while this module belongs to an open component.
    Evaluating { index: usize },
    /// Body parked at top-level await, or waiting on async
    /// dependencies (`[[AsyncEvaluation]]` is true).
    EvaluatingAsync,
    /// Evaluation finished — successfully, or with
    /// `evaluation_error` caching the thrown completion.
    Evaluated,
}

/// Destination of a live binding. The linker names providers by URL.
/// Executable imports address the same providers by immutable realm index.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResolvedBinding<M = Arc<str>> {
    /// Read a live environment slot.
    Slot {
        /// Canonical URL of the defining module.
        module: M,
        /// Index in the defining module's root lexical context.
        slot: u16,
    },
    /// A host installer supplies an object rather than a lexical context.
    Host {
        /// Canonical host specifier.
        module: M,
        /// Property supplied by the installer.
        name: String,
    },
    /// Materialize the target module's namespace.
    Namespace {
        /// Canonical URL of the target module.
        module: M,
        /// Preserve the import phase of a deferred namespace.
        deferred: bool,
    },
}

/// Final namespace published with the initializer. Ambiguous names are absent.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModuleExports {
    /// Live targets, including names supplied by host installers.
    pub bindings: std::collections::BTreeMap<String, ResolvedBinding>,
}

/// Only the executable instance owns these realm-relative indices. Shared
/// bytecode and lazy compilation requests remain independent of the realm.
#[derive(Debug)]
pub(crate) enum ModuleImports {
    Graph(std::collections::HashMap<String, Arc<SourceImports>>),
    /// Lazy and direct eval chunks inherit one source, even when their
    /// diagnostic URL is the synthetic eval label.
    Single(Arc<SourceImports>),
}

impl ModuleImports {
    pub(crate) fn for_source(&self, url: &str) -> Option<&Arc<SourceImports>> {
        match self {
            Self::Graph(by_url) => by_url.get(url),
            Self::Single(table) => Some(table),
        }
    }
}

/// Only the names and binding order cross back into dynamic compilation.
#[derive(Debug)]
pub(crate) struct SourceImports {
    pub(crate) bindings: Arc<[otter_bytecode::ImportBinding]>,
    pub(crate) targets: Box<[ResolvedBinding<usize>]>,
}

/// The first graph to publish a source owns its code and live export table.
#[derive(Debug)]
pub(crate) struct ModuleSource {
    pub(crate) context: crate::ExecutionContext,
    request_index: Option<usize>,
    pub(crate) exports: ModuleExports,
    /// The root lexical context, or undefined if no slots are needed.
    pub(crate) environment: RootCell<Value>,
    /// A declaration-only source has no evaluation entry.
    pub(crate) entry: Option<u32>,
}

impl ModuleSource {
    /// Always follow the current traced environment. An import never caches a
    /// moving context handle or a copy of the exported value.
    pub(crate) fn read_slot(
        &self,
        heap: &otter_gc::GcHeap,
        slot: u16,
    ) -> Result<Value, crate::VmError> {
        let context = self
            .environment
            .get()
            .as_context()
            .ok_or(crate::VmError::InvalidOperand)?;
        crate::context::read_slot(heap, context, slot).ok_or(crate::VmError::InvalidOperand)
    }
}

/// Source exports live in the lexical context. Only hosts have property storage.
#[derive(Debug)]
pub(crate) enum ModuleEnvironment {
    Host(RootCell<crate::JsObject>),
    Source(ModuleSource),
}

/// Evaluation-phase state of one Cyclic Module Record (§16.2.1.4).
#[derive(Debug)]
pub(crate) struct ModuleRecordState {
    pub(crate) environment: ModuleEnvironment,
    pub(crate) namespace: Option<RootCell<crate::JsObject>>,
    pub(crate) deferred_namespace: Option<RootCell<crate::JsObject>>,
    /// `[[Status]]` (evaluation slice).
    pub(crate) status: ModuleStatus,
    /// `[[HasTLA]]` — the module's `<module-init>` is async.
    pub(crate) has_tla: bool,
    /// `[[AsyncEvaluationOrder]]` — `Some` iff `[[AsyncEvaluation]]`
    /// is true; the counter preserves the spec's true-ordering for
    /// AsyncModuleExecutionFulfilled's sorted ancestor gather.
    pub(crate) async_order: Option<u64>,
    /// `[[CycleRoot]]` — only non-root members name another record, set
    /// when the component is popped off the evaluation stack. Waiters
    /// on any cycle member register on the root so they observe the
    /// whole cycle's settlement.
    pub(crate) cycle_root: Option<Arc<str>>,
    /// `[[PendingAsyncDependencies]]` — direct dependencies still
    /// evaluating async. The module's own body runs when this hits 0.
    pub(crate) pending_async_dependencies: usize,
    /// `[[AsyncParentModules]]` — importers waiting on this module's
    /// async settlement, notified by the fulfilled/rejected walks.
    pub(crate) async_parent_modules: Vec<Arc<str>>,
    /// `[[TopLevelCapability]]`-shaped gate: pending while the module
    /// (or its async subtree) evaluates, settled by
    /// AsyncModuleExecutionFulfilled / Rejected. Present for every
    /// module that evaluates async, not only cycle roots.
    pub(crate) evaluation_promise: Option<RootCell<otter_gc::Gc<crate::promise::PromiseBody>>>,
    /// `[[EvaluationError]]` — cached thrown completion, rethrown on
    /// every later evaluation request.
    pub(crate) evaluation_error: Option<RootCell<Value>>,
}

impl ModuleRecordState {
    pub(crate) fn linked(
        context: &crate::ExecutionContext,
        url: &str,
        environment: Value,
        function: Option<&otter_bytecode::Function>,
        exports: ModuleExports,
    ) -> Self {
        let source = ModuleSource {
            context: context.clone(),
            request_index: context.linked_module().request_index(url),
            exports,
            environment: RootCell::new(environment),
            entry: function.filter(|f| !f.code.is_empty()).map(|f| f.id),
        };
        Self::new(
            ModuleEnvironment::Source(source),
            function.is_some_and(|f| f.is_async),
        )
    }

    pub(crate) fn hosted(environment: crate::JsObject) -> Self {
        Self::new(ModuleEnvironment::Host(RootCell::new(environment)), false)
    }

    pub(crate) fn source(&self) -> Option<&ModuleSource> {
        match &self.environment {
            ModuleEnvironment::Source(source) => Some(source),
            ModuleEnvironment::Host(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn source_mut(&mut self) -> Option<&mut ModuleSource> {
        match &mut self.environment {
            ModuleEnvironment::Source(source) => Some(source),
            ModuleEnvironment::Host(_) => None,
        }
    }

    fn new(environment: ModuleEnvironment, has_tla: bool) -> Self {
        Self {
            status: match environment {
                ModuleEnvironment::Source(_) => ModuleStatus::New,
                ModuleEnvironment::Host(_) => ModuleStatus::Evaluated,
            },
            environment,
            has_tla,
            namespace: None,
            deferred_namespace: None,
            async_order: None,
            cycle_root: None,
            pending_async_dependencies: 0,
            async_parent_modules: Vec::new(),
            evaluation_promise: None,
            evaluation_error: None,
        }
    }

    /// Literal dynamic imports are preloaded for resolution only.
    pub(crate) fn static_requests(&self) -> impl DoubleEndedIterator<Item = (&str, bool)> {
        self.source()
            .and_then(|source| {
                Some(&source.context.linked_module().module_resolutions[source.request_index?])
            })
            .into_iter()
            .flat_map(|group| &group.edges)
            .filter_map(otter_bytecode::ModuleResolution::static_target)
    }

    pub(crate) fn trace(&self, pass: &mut otter_gc::RootTrace<'_>) {
        match &self.environment {
            ModuleEnvironment::Host(env) => env.trace_handle(pass),
            ModuleEnvironment::Source(source) => {
                source.environment.trace_extra(pass);
            }
        }
        for object in [&self.namespace, &self.deferred_namespace]
            .into_iter()
            .flatten()
        {
            object.trace_handle(pass);
        }
        if let Some(error) = &self.evaluation_error {
            error.trace_extra(pass);
        }
        if let Some(promise) = &self.evaluation_promise {
            promise.trace_handle(pass);
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture(url: &str, environment: Option<Value>) -> Self {
        let mut module = crate::test_support::minimal_bytecode_module(url);
        module.functions[0].module_url = url.into();
        let context = crate::ExecutionContext::from_module(module, Default::default()).unwrap();
        let mut record = Self::linked(
            &context,
            url,
            environment.unwrap_or_else(Value::undefined),
            None,
            ModuleExports::default(),
        );
        record.status = ModuleStatus::Evaluated;
        record
    }

    pub(crate) fn error(&self) -> Option<Value> {
        self.evaluation_error.as_ref().map(RootCell::get)
    }

    pub(crate) fn gate(&self) -> Option<JsPromiseHandle> {
        self.evaluation_promise.as_ref().map(RootCell::get_promise)
    }
}

impl Interpreter {
    /// Resolve static imports after all environments in a cycle exist.
    /// A re-export already names its final provider, including host aliases.
    pub(crate) fn link_module_imports(
        &self,
        context: &crate::ExecutionContext,
    ) -> Result<(), crate::NativeError> {
        use crate::NativeError::InvalidOperand;
        let records = &self.cached_roots().realm.module_records;
        let index = |url: &Arc<str>| records.get_index_of(url).ok_or(InvalidOperand);
        let mut imports = std::collections::HashMap::new();
        for group in &context.linked_module().module_resolutions {
            if group.bindings.is_empty() {
                continue;
            }
            let mut targets = Vec::with_capacity(group.bindings.len());
            for binding in group.bindings.iter() {
                let (url, deferred) = group
                    .binding_request(binding)
                    .and_then(otter_bytecode::ModuleResolution::static_target)
                    .ok_or(InvalidOperand)?;
                let (module, _, record) = records.get_full(url).ok_or(InvalidOperand)?;
                targets.push(match (&binding.name, &record.environment) {
                    (None, _) => ResolvedBinding::Namespace { module, deferred },
                    (Some(name), ModuleEnvironment::Host(_)) => ResolvedBinding::Host {
                        module,
                        name: name.clone(),
                    },
                    (Some(name), ModuleEnvironment::Source(source)) => {
                        match source.exports.bindings.get(name).ok_or_else(|| {
                            crate::NativeError::SyntaxError {
                                name: "import",
                                reason: format!("missing export '{name}' from '{url}'"),
                            }
                        })? {
                            ResolvedBinding::Slot { module, slot } => ResolvedBinding::Slot {
                                module: index(module)?,
                                slot: *slot,
                            },
                            ResolvedBinding::Host { module, name } => ResolvedBinding::Host {
                                module: index(module)?,
                                name: name.clone(),
                            },
                            ResolvedBinding::Namespace { module, deferred } => {
                                ResolvedBinding::Namespace {
                                    module: index(module)?,
                                    deferred: *deferred,
                                }
                            }
                        }
                    }
                });
            }
            imports.insert(
                group.referrer.clone(),
                Arc::new(SourceImports {
                    bindings: group.bindings.clone(),
                    targets: targets.into_boxed_slice(),
                }),
            );
        }
        if !imports.is_empty() {
            context
                .executable_module()
                .imports
                .set(ModuleImports::Graph(imports))
                .map_err(|_| InvalidOperand)?;
        }
        Ok(())
    }

    /// Reuse the realm's canonical key when a URL must outlive a lookup.
    pub(crate) fn module_entry(&self, url: &str) -> Option<(&Arc<str>, &ModuleRecordState)> {
        self.cached_roots().realm.module_records.get_key_value(url)
    }

    /// Absence is distinct from a linked module awaiting evaluation.
    pub(crate) fn module_record(&self, url: &str) -> Option<&ModuleRecordState> {
        self.cached_roots().realm.module_records.get(url)
    }

    pub(crate) fn module_record_mut(
        &mut self,
        url: &str,
    ) -> Result<&mut ModuleRecordState, crate::VmError> {
        self.cached_roots_mut()
            .realm
            .module_records
            .get_mut(url)
            .ok_or(crate::VmError::InvalidOperand)
    }

    /// A canonical URL keeps its first owner for the lifetime of this realm.
    pub(crate) fn insert_module_record(
        &mut self,
        url: Arc<str>,
        record: ModuleRecordState,
    ) -> Result<(), crate::NativeError> {
        let indexmap::map::Entry::Vacant(slot) =
            self.cached_roots_mut().realm.module_records.entry(url)
        else {
            return Err(crate::NativeError::InvalidOperand);
        };
        slot.insert(record);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn register_module_env(&mut self, url: Arc<str>, env: crate::JsObject) {
        let record = ModuleRecordState::hosted(env);
        self.insert_module_record(url, record).unwrap();
    }
}
