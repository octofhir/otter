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
//! - Environment, metadata, closure, namespaces, gate and error are GC roots, traced
//!   through their own cells in both the active and parked realms.
//! - A record with `evaluation_error` set is always `Evaluated`
//!   (§16.2.1.5 step 8: an abrupt completion transitions every module
//!   on the stack to `evaluated`).
//! - Only registration inserts a record. Environment, import metadata and
//!   the validated initializer are mandatory even for hosted modules.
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

/// Destination of an exported name, including host names discovered at execution. A slot may
/// have any string name, including one resembling a namespace marker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResolvedBinding {
    /// Read a live environment slot.
    Slot {
        /// Canonical URL of the defining module.
        module: Arc<str>,
        /// Local name of the defining binding, shared by all its export aliases.
        name: String,
    },
    /// A host star forwards the same name. Distinct providers make it
    /// ambiguous, which must persist across subsequent stars.
    HostStar {
        /// The sole provider, or None for a conflict.
        module: Option<Arc<str>>,
    },
    /// Materialize the target module's namespace.
    Namespace {
        /// Canonical URL of the target module.
        module: Arc<str>,
        /// Preserve the import phase of a deferred namespace.
        deferred: bool,
    },
}

/// Module namespace facts published with the initializer. A host star
/// contributes names only when its environment has been installed.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModuleExports {
    /// Live targets, including names supplied by host installers.
    pub bindings: std::collections::BTreeMap<String, ResolvedBinding>,
    /// The module also forwards names from a host-defined environment.
    pub has_host_star: bool,
}

impl ModuleExports {
    pub(crate) fn binding(&self, name: &str) -> Option<&ResolvedBinding> {
        self.bindings
            .get(name)
            .filter(|binding| !matches!(binding, ResolvedBinding::HostStar { module: None }))
    }

    /// Direct exports take precedence. Converging paths to the same
    /// provider agree, and no later provider can undo an ambiguity.
    pub(crate) fn forward_host_name(&mut self, name: String, source: Arc<str>) {
        use std::collections::btree_map::Entry;
        if name == "default" {
            return;
        }
        match self.bindings.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(ResolvedBinding::HostStar {
                    module: Some(source),
                });
            }
            Entry::Occupied(mut entry) => {
                if let ResolvedBinding::HostStar { module } = entry.get_mut()
                    && module.as_ref() != Some(&source)
                {
                    *module = None;
                }
            }
        }
    }
}

/// Evaluation-phase state of one Cyclic Module Record (§16.2.1.4).
#[derive(Debug)]
pub(crate) struct ModuleRecordState {
    /// A later graph can refer to this URL using a different chunk.
    /// Its initializer must never replace the first published owner.
    pub(crate) context: crate::ExecutionContext,
    pub(crate) function_id: u32,
    /// Index into this context's immutable request table, absent for leaves.
    request_index: Option<usize>,
    /// The host publishes the environment and import metadata together.
    pub(crate) environment: RootCell<crate::JsObject>,
    /// Link and evaluation share one closure over the module's bindings.
    pub(crate) init_closure: Option<RootCell<Value>>,
    pub(crate) hoisted: bool,
    pub(crate) namespace: Option<RootCell<crate::JsObject>>,
    pub(crate) deferred_namespace: Option<RootCell<crate::JsObject>>,
    /// Live re-export targets, or direct host environment lookup when absent.
    pub(crate) exports: Option<ModuleExports>,
    /// The host's null-prototype metadata object, shared by hoist and body.
    pub(crate) import_meta: RootCell<crate::JsObject>,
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
    pub(crate) fn new(
        context: &crate::ExecutionContext,
        function: &otter_bytecode::Function,
        environment: crate::JsObject,
        import_meta: crate::JsObject,
        exports: Option<ModuleExports>,
    ) -> Self {
        Self {
            context: context.clone(),
            function_id: function.id,
            request_index: context.linked_module().request_index(&function.module_url),
            environment: RootCell::new(environment),
            import_meta: RootCell::new(import_meta),
            exports,
            has_tla: function.is_async,
            init_closure: None,
            hoisted: false,
            namespace: None,
            deferred_namespace: None,
            status: ModuleStatus::New,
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
        use otter_bytecode::ModuleRequestKind;
        let edges = match self.request_index {
            Some(index) => self.context.linked_module().module_resolutions[index]
                .edges
                .as_slice(),
            None => &[],
        };
        edges.iter().filter_map(|edge| {
            let deferred = match edge.kind {
                ModuleRequestKind::Eager => false,
                ModuleRequestKind::Deferred => true,
                ModuleRequestKind::Dynamic => return None,
            };
            Some((edge.target.as_str(), deferred))
        })
    }

    pub(crate) fn trace(&self, pass: &mut otter_gc::RootTrace<'_>) {
        self.environment.trace_handle(pass);
        self.import_meta.trace_handle(pass);
        for object in [&self.namespace, &self.deferred_namespace]
            .into_iter()
            .flatten()
        {
            object.trace_handle(pass);
        }
        if let Some(closure) = &self.init_closure {
            closure.trace_extra(pass);
        }
        if let Some(error) = &self.evaluation_error {
            error.trace_extra(pass);
        }
        if let Some(promise) = &self.evaluation_promise {
            promise.trace_handle(pass);
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture(url: &str, env: crate::JsObject) -> Self {
        let mut module = crate::test_support::minimal_bytecode_module(url);
        module.functions[0].module_url = url.into();
        let context = crate::ExecutionContext::from_module(module, Default::default()).unwrap();
        let mut record = Self::new(&context, context.function(0).unwrap(), env, env, None);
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
        let std::collections::hash_map::Entry::Vacant(slot) =
            self.cached_roots_mut().realm.module_records.entry(url)
        else {
            return Err(crate::NativeError::InvalidOperand);
        };
        slot.insert(record);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn register_module_env(&mut self, url: Arc<str>, env: crate::JsObject) {
        let record = ModuleRecordState::fixture(&url, env);
        self.insert_module_record(url, record).unwrap();
    }
}
