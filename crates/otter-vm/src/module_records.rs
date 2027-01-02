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

/// Destination of an exported name, fixed at instantiation. A slot may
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
    /// Materialize the target module's namespace.
    Namespace {
        /// Canonical URL of the target module.
        module: Arc<str>,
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

/// The first graph to publish a source owns its code and live export table.
#[derive(Debug)]
pub(crate) struct ModuleSource {
    pub(crate) context: crate::ExecutionContext,
    pub(crate) function_id: u32,
    request_index: Option<usize>,
    pub(crate) exports: ModuleExports,
    /// The prologue transfers this root to the shared lexical context.
    pub(crate) pending_meta: Option<RootCell<crate::JsObject>>,
    pub(crate) init_closure: Option<RootCell<Value>>,
    pub(crate) hoisted: bool,
}

/// Evaluation-phase state of one Cyclic Module Record (§16.2.1.4).
#[derive(Debug)]
pub(crate) struct ModuleRecordState {
    pub(crate) environment: RootCell<crate::JsObject>,
    /// An installed host is complete and reads its environment directly.
    pub(crate) source: Option<ModuleSource>,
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
        function: &otter_bytecode::Function,
        environment: crate::JsObject,
        import_meta: Option<crate::JsObject>,
        exports: ModuleExports,
    ) -> Self {
        let source = ModuleSource {
            context: context.clone(),
            function_id: function.id,
            request_index: context.linked_module().request_index(&function.module_url),
            pending_meta: import_meta.map(RootCell::new),
            exports,
            init_closure: None,
            hoisted: false,
        };
        Self::new(environment, Some(source), function.is_async)
    }

    pub(crate) fn hosted(environment: crate::JsObject) -> Self {
        Self::new(environment, None, false)
    }

    fn new(environment: crate::JsObject, source: Option<ModuleSource>, has_tla: bool) -> Self {
        Self {
            status: if source.is_some() {
                ModuleStatus::New
            } else {
                ModuleStatus::Evaluated
            },
            source,
            environment: RootCell::new(environment),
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
        self.source
            .as_ref()
            .and_then(|source| {
                Some(&source.context.linked_module().module_resolutions[source.request_index?])
            })
            .into_iter()
            .flat_map(|group| &group.edges)
            .filter_map(otter_bytecode::ModuleResolution::static_target)
    }

    pub(crate) fn trace(&self, pass: &mut otter_gc::RootTrace<'_>) {
        self.environment.trace_handle(pass);
        if let Some(source) = &self.source {
            if let Some(meta) = &source.pending_meta {
                meta.trace_handle(pass);
            }
            if let Some(closure) = &source.init_closure {
                closure.trace_extra(pass);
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
    pub(crate) fn fixture(url: &str, env: crate::JsObject) -> Self {
        let mut module = crate::test_support::minimal_bytecode_module(url);
        module.functions[0].module_url = url.into();
        let context = crate::ExecutionContext::from_module(module, Default::default()).unwrap();
        let mut record = Self::linked(
            &context,
            context.function(0).unwrap(),
            env,
            Some(env),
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
        let record = ModuleRecordState::hosted(env);
        self.insert_module_record(url, record).unwrap();
    }
}
