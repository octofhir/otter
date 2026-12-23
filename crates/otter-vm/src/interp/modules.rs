//! Module-graph runtime state: init, envs, namespaces, dynamic import.
//!
//! # Contents
//! `run_module_init`/`run_module_init_hoist`, dynamic-import settlement,
//! module environment/namespace registries, and cross-module binding
//! resolution.
//!
//! # Invariants
//! Namespace objects are created lazily and cached per URL; module
//! environments registered here are GC roots via the trace surface. Namespace
//! allocation failures retain their allocator cause and never publish a cache
//! entry; absence means an unknown environment, not a failed allocation.
//! Module init re-entry always appends above an [`ActivationFloor`] on the
//! caller's rooted [`ActivationStack`]; it never publishes a second frame stack
//! or snapshots register roots.
#![forbid(unsafe_code)]
#![allow(unused_imports)]
use crate::*;

impl Interpreter {
    /// Settle a pending dynamic-import promise registered under
    /// `token`. Routes through the standard promise dispatch path
    /// so reactions land on the per-isolate microtask queue;
    /// callers are expected to drain microtasks after calling
    /// this. A missing or already-settled token is a silent no-op.
    pub fn settle_dynamic_import(
        &mut self,
        token: u64,
        outcome: Result<Value, Value>,
    ) -> Option<ExecutionContext> {
        // Host-settlement entry point: runs outside any rooted VM
        // scope, and settling can allocate reaction records — root
        // the runtime state for the duration.
        self.with_runtime_roots(|vm| vm.settle_dynamic_import_inner(token, outcome))
    }

    pub(crate) fn settle_dynamic_import_inner(
        &mut self,
        token: u64,
        outcome: Result<Value, Value>,
    ) -> Option<ExecutionContext> {
        let (promise, context) = self.dynamic_import_registry.take(token)?;
        let jobs = match outcome {
            Ok(value) => crate::JsPromise::fulfill(&promise, &mut self.gc_heap, value),
            Err(reason) => crate::JsPromise::reject(&promise, &mut self.gc_heap, reason),
        };
        // An `import()` nobody awaits rejects like any other promise nobody
        // handles.
        self.note_settle_rejection(&jobs, Some(&context));
        for j in jobs.jobs {
            self.microtasks.enqueue(j);
        }
        Some(context)
    }

    /// Run one dynamically loaded module init to completion or first
    /// suspension. Mirrors `run_inner`'s entry wiring: a top-level-await
    /// module body compiles to an async `<main>`, which needs an async
    /// result promise before `Op::Await` can park the frame (§16.2.1.9
    /// ExecuteAsyncModule). Returns that promise for async inits so the
    /// dynamic-import machinery can defer settlement until the module
    /// body actually finishes; sync inits return `None` after running
    /// to completion.
    ///
    /// # Errors
    /// Propagates any `VmError` thrown synchronously by the init body.
    pub fn run_module_init(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        env: Value,
        import_meta: Value,
    ) -> Result<Option<crate::promise::JsPromiseHandle>, VmError> {
        self.run_module_init_phase(stack, context, function_id, env, import_meta, false)
    }

    /// Link-phase init invocation — runs only the §16.2.1.7
    /// InitializeEnvironment prologue (export TDZ slots + hoisted
    /// function instantiation) and returns before any body statement.
    pub fn run_module_init_hoist(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        env: Value,
        import_meta: Value,
    ) -> Result<(), VmError> {
        self.run_module_init_phase(stack, context, function_id, env, import_meta, true)
            .map(|_| ())
    }

    pub(crate) fn run_module_init_phase(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        env: Value,
        import_meta: Value,
        hoist_phase: bool,
    ) -> Result<Option<crate::promise::JsPromiseHandle>, VmError> {
        self.enter_sync_reentry()?;
        let result =
            self.run_module_init_inner(stack, context, function_id, env, import_meta, hoist_phase);
        self.leave_sync_reentry();
        result
    }

    pub(crate) fn run_module_init_inner(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        env: Value,
        import_meta: Value,
        hoist_phase: bool,
    ) -> Result<Option<crate::promise::JsPromiseHandle>, VmError> {
        let floor = stack.floor();
        let result = self.with_handle_scope(|interp, scope| {
            let env = interp.scoped_value(scope, env);
            let import_meta = interp.scoped_value(scope, import_meta);
            let function = context
                .exec_function(function_id)
                .ok_or(VmError::InvalidOperand)?;
            // The module environment record: link-phase and
            // evaluation-phase invocations run one persistent SELF closure
            // over the module-scope context, so hoisted closures and the body
            // bind the same module-scope storage.
            let module_url: std::sync::Arc<str> =
                std::sync::Arc::from(function.module_url.as_ref());
            let self_value = if let Some(closure) = interp.module_init_closures.get(&module_url) {
                closure.get()
            } else {
                let closure = interp.alloc_module_init_closure(context, function)?;
                interp
                    .module_init_closures
                    .insert(module_url, gc_trace::RootCell::new(closure));
                closure
            };
            let mut frame =
                crate::PreparedCall::for_code_block(function, None, self_value, Value::undefined());
            let env_value = interp.escape_scoped(env);
            let import_meta_value = interp.escape_scoped(import_meta);
            let args: SmallVec<[Value; 8]> =
                smallvec::smallvec![env_value, import_meta_value, Value::boolean(hoist_phase)];
            if let Err(error) = interp.bind_bytecode_call_arguments(function, &mut frame, args) {
                interp.release_frames_above(stack, floor);
                return Err(error);
            }
            stack.push(frame);
            let init_promise = if function.is_async {
                let result = promise_dispatch::PromiseBuilder::with_context(Some(context.clone()))
                    .pending_stack_rooted(interp, stack)?;
                stack
                    .update_pending(|frame| {
                        interp.prepared_set_async_state(
                            frame,
                            AsyncFrameState {
                                result_promise: result,
                            },
                        )
                    })
                    .expect("init inputs were just queued");
                Some(interp.scoped_value(scope, Value::promise(result)))
            } else {
                None
            };
            let dispatch = interp.dispatch_loop_above_rooted(context, stack, floor);
            interp.release_frames_above(stack, floor);
            dispatch?;
            Ok(init_promise.map(|promise| {
                interp
                    .escape_scoped(promise)
                    .as_promise()
                    .expect("rooted module init promise remains a promise")
            }))
        });
        if result.is_err() {
            self.release_frames_above(stack, floor);
        }
        result
    }

    /// Defer settlement of dynamic-import `token` until the gating
    /// async module-init promise settles — the target's init promise,
    /// pushed last by the evaluation DFS (spec `[[TopLevelCapability]]`
    /// shape, §16.2.1.9). A rejection rejects the import; fulfilment
    /// resolves it with the namespace registered for `namespace_url`.
    ///
    /// # Errors
    /// Returns `VmError` only for allocation failure while building
    /// the reaction callables.
    pub fn settle_dynamic_import_on_async_inits(
        &mut self,
        context: &ExecutionContext,
        token: u64,
        promises: Vec<crate::promise::JsPromiseHandle>,
        namespace_url: std::sync::Arc<str>,
    ) -> Result<(), VmError> {
        debug_assert!(!promises.is_empty());
        let Some(gate) = promises.last().copied() else {
            return Ok(());
        };
        // The gate and both reaction handlers move under the allocations
        // below; each rides an iteration-anchor slot and is re-read before
        // the reaction registers.
        let gate_slot = self.push_iteration_anchor(Value::promise(gate)) - 1;
        let outcome = (|this: &mut Self| -> Result<(), VmError> {
            let url = namespace_url;
            let on_fulfilled =
                crate::native_function::native_value_with_captures_unchecked_with_roots(
                    &mut this.gc_heap,
                    "dynamicImportInitFulfilled",
                    SmallVec::new(),
                    &mut |_visitor| {},
                    move |ncx, _args, _captures| {
                        let interp = ncx.interp_mut();
                        let namespace = interp
                            .get_or_create_module_namespace(&url)
                            .map_err(NativeError::from)?
                            .ok_or(NativeError::InvalidOperand)?;
                        let namespace = Value::object(namespace);
                        let _ = interp.settle_dynamic_import(token, Ok(namespace));
                        Ok(Value::undefined())
                    },
                )?;
            let fulfilled_slot = this.push_iteration_anchor(on_fulfilled) - 1;
            let on_rejected =
                crate::native_function::native_value_with_captures_unchecked_with_roots(
                    &mut this.gc_heap,
                    "dynamicImportInitRejected",
                    SmallVec::new(),
                    &mut |_visitor| {},
                    move |ncx, args, _captures| {
                        let reason = args.argument(0);
                        let _ = ncx.interp_mut().settle_dynamic_import(token, Err(reason));
                        Ok(Value::undefined())
                    },
                )?;
            let rejected_slot = this.push_iteration_anchor(on_rejected) - 1;
            let capability = promise_dispatch::PromiseBuilder::with_context(Some(context.clone()))
                .capability(this)?;
            let gate = this
                .iteration_anchor(gate_slot)
                .as_promise()
                .expect("anchored dynamic-import gate survives reaction allocation");
            let on_fulfilled = this.iteration_anchor(fulfilled_slot);
            let on_rejected = this.iteration_anchor(rejected_slot);
            let outcome = this.register_promise_reactions(
                gate,
                Some(on_fulfilled),
                Some(on_rejected),
                capability,
                Some(context.clone()),
            )?;
            if let Some(job) = outcome.immediate_job {
                this.microtasks.enqueue(job);
            }
            Ok(())
        })(self);
        self.pop_iteration_anchors_to(gate_slot);
        outcome
    }
}

impl Interpreter {
    /// Register or overwrite a module's `module_env` object so
    /// later [`Op::ImportNamespace`] dispatches can resolve
    /// references to it.
    ///
    /// Called by the runtime's module-graph driver as it walks
    /// the topological order — once a module's `<module-init>`
    /// has run and populated its env, the driver records it
    /// here keyed by canonical URL.
    pub fn register_module_env(&mut self, url: std::sync::Arc<str>, env: JsObject) {
        self.module_environments
            .insert(url, gc_trace::RootCell::new(env));
    }

    /// Look up the cached namespace object for a host-installed builtin
    /// module specifier (e.g. `otter:kv`). The cache survives
    /// [`Self::reset_module_state`], so every loader (ESM graph, CommonJS
    /// `require`) observes the identical namespace for the isolate's life.
    #[must_use]
    pub fn host_module_env_cached(&self, specifier: &str) -> Option<JsObject> {
        self.host_module_env_cache
            .get(specifier)
            .map(gc_trace::RootCell::get)
    }

    /// Record a freshly installed builtin-module namespace so later loads of
    /// `specifier` — from any loader, in any later program run — reuse it
    /// instead of re-running the installer.
    pub fn cache_host_module_env(&mut self, specifier: std::sync::Arc<str>, env: JsObject) {
        self.host_module_env_cache
            .insert(specifier, gc_trace::RootCell::new(env));
    }

    /// Register a module's §16.2.1.6 ResolveExport table (exported name
    /// → `(defining_module, binding)`), computed by the linker. Read by
    /// the Module Namespace Exotic Object MOP forks and
    /// [`Op::LoadImportBinding`] so re-exported / star-exported names
    /// resolve to the defining module's live binding. Overwrites any
    /// prior table for `url`; cleared by [`Self::reset_module_state`].
    pub fn register_module_resolved_exports(
        &mut self,
        url: std::sync::Arc<str>,
        table: std::collections::BTreeMap<String, (std::sync::Arc<str>, String)>,
    ) {
        self.module_resolved_exports.insert(url, table);
    }

    /// Borrow a module's `module_env` JsObject by URL. Returns
    /// `None` when the URL is unknown — the runtime surfaces
    /// that as a catchable diagnostic upstream rather than
    /// silently filling with `undefined`.
    #[must_use]
    pub fn module_env(&self, url: &str) -> Option<JsObject> {
        self.module_environments
            .get(url)
            .map(gc_trace::RootCell::get)
    }

    /// Drop every recorded module environment + resolution cache entry.
    ///
    /// Normal top-level module runs intentionally do not call this: a realm's
    /// canonical-URL module map survives across entry graphs, as required by
    /// browser embeddings. Realm disposal drops the complete realm state.
    pub fn reset_module_state(&mut self) {
        self.module_environments.clear();
        self.module_init_closures.clear();
        self.module_hoisted.clear();
        self.module_resolution_cache.clear();
        self.module_records.clear();
        self.next_module_async_order = 0;
        self.deferred_namespaces.clear();
        self.module_namespaces.clear();
        self.module_resolved_exports.clear();
    }

    /// Resolve a specifier a running module named at run time — a
    /// dynamic `import("./x")` — to the target module's `module_env`.
    /// Static imports do not come through here: their target is
    /// resolved at compile time and rides the instruction. Returns
    /// `None` when the linker registered no resolution for the
    /// `(referrer, specifier)` pair, or when the resolution pointed at
    /// a URL no `module_env` has been recorded for yet.
    ///
    /// # Algorithm
    /// 1. Look in `module_resolution_cache` keyed by
    ///    `(referrer, specifier)`. Fast path: pre-built entry,
    ///    one hashmap probe.
    /// 2. On miss, scan
    ///    [`otter_bytecode::BytecodeModule::module_resolutions`]
    ///    for the matching triple, populate the cache, return.
    /// 3. With the resolved target URL in hand, look up the
    ///    `module_env` in `module_environments`.
    ///
    /// # Invariants
    /// - `module_resolutions` is small (one entry per actual
    ///   import edge in the graph), so the linear scan on
    ///   miss is cheap. Real engines reach for a hashmap;
    ///   the foundation prefers a flat vector that round-trips
    ///   cleanly through the bytecode dump.
    pub(crate) fn resolve_module_namespace(
        &mut self,
        context: &ExecutionContext,
        referrer: &str,
        specifier: &str,
    ) -> Option<JsObject> {
        let referrer_rc: std::sync::Arc<str> = std::sync::Arc::from(referrer);
        let key = (referrer_rc.clone(), specifier.to_string());
        let target_url = if let Some(hit) = self.module_resolution_cache.get(&key) {
            hit.clone()
        } else {
            let target = context.module_resolution_target(referrer, specifier, None)?;
            let target_rc: std::sync::Arc<str> = std::sync::Arc::from(target);
            self.module_resolution_cache.insert(key, target_rc.clone());
            target_rc
        };
        self.module_environments
            .get(target_url.as_ref())
            .map(gc_trace::RootCell::get)
    }

    /// Eager Module Namespace Exotic Object (§10.4.6) wrapping the
    /// environment of `target_url`, created on first use and cached so
    /// every `import * as ns` / re-export of the same module yields the
    /// identical object.
    /// An unknown module environment returns `Ok(None)`. Allocation failure
    /// retains the exact allocator cause and leaves the namespace cache empty.
    ///
    /// # Errors
    /// Returns the actual namespace object's allocation error.
    pub fn get_or_create_module_namespace(
        &mut self,
        target_url: &str,
    ) -> Result<Option<JsObject>, otter_gc::OutOfMemory> {
        let target_rc: std::sync::Arc<str> = std::sync::Arc::from(target_url);
        if let Some(ns) = self.module_namespaces.get(&target_rc) {
            return Ok(Some(ns.get()));
        }
        let Some(env) = self
            .module_environments
            .get(&target_rc)
            .map(gc_trace::RootCell::get)
        else {
            return Ok(None);
        };
        let ns = self.alloc_module_namespace_object(env, target_rc.clone())?;
        self.module_namespaces
            .insert(target_rc, gc_trace::RootCell::new(ns));
        Ok(Some(ns))
    }

    /// §10.4.6 namespace string-key resolution. Resolves `name` through
    /// `ns_obj`'s module §16.2.1.6 ResolveExport table to the live
    /// binding value. Returns `Ok(Some(value))` when `name` is an exported
    /// binding — the value may be the TDZ hole, which the caller maps to
    /// a `ReferenceError` (§10.4.6.8 step 9). Returns `Ok(None)` when `name`
    /// is not exported. A re-exported / star-exported name resolves to
    /// the *defining* module's live environment, not a snapshot. The
    /// `"*namespace*"` binding (`export * as ns`) resolves to the
    /// defining module's namespace object. Unmodeled (host) modules with
    /// no table fall back to reading the wrapped environment directly.
    pub(crate) fn module_namespace_get_binding(
        &mut self,
        ns_obj: JsObject,
        name: &str,
    ) -> Result<Option<Value>, VmError> {
        let Some(url) = crate::object::module_namespace_url(ns_obj, &self.gc_heap) else {
            return Ok(None);
        };
        self.resolve_module_binding(&url, name)
    }

    /// §16.2.1.6 ResolveExport + §9.1.1.5 GetBindingValue for one
    /// `(module_url, exported name)` pair. Returns the defining module's
    /// live binding value (possibly the TDZ hole), the defining module's
    /// namespace object for the `"*namespace*"` sentinel, or `Ok(None)` when
    /// the name is not exported. Backs both the namespace MOP forks and
    /// [`Op::LoadImportBinding`]. Unmodeled (host) modules with no table
    /// read their environment directly by name. Namespace creation failures
    /// propagate as local allocation errors rather than becoming absent exports.
    pub(crate) fn resolve_module_binding(
        &mut self,
        module_url: &str,
        name: &str,
    ) -> Result<Option<Value>, VmError> {
        if let Some(table) = self.module_resolved_exports.get(module_url) {
            let Some((defmod, binding)) = table.get(name) else {
                return Ok(None);
            };
            if binding == "*namespace*" {
                let defmod = std::sync::Arc::clone(defmod);
                return Ok(self
                    .get_or_create_module_namespace(&defmod)?
                    .map(Value::object));
            }
            if binding == "*deferred-namespace*" {
                return self
                    .get_or_create_deferred_namespace(std::sync::Arc::clone(defmod))
                    .map(|namespace| Some(Value::object(namespace)));
            }
            let Some(env) = self
                .module_environments
                .get(defmod)
                .map(gc_trace::RootCell::get)
            else {
                return Ok(None);
            };
            return Ok(Some(
                crate::object::get(env, &self.gc_heap, binding).unwrap_or_else(Value::hole),
            ));
        }
        let Some(env) = self
            .module_environments
            .get(module_url)
            .map(gc_trace::RootCell::get)
        else {
            return Ok(None);
        };
        Ok(crate::object::get(env, &self.gc_heap, name))
    }

    /// Exported string names a namespace exposes — its ResolveExport
    /// table keys (already ascending), or the wrapped env keys for
    /// unmodeled (host) modules. Used by the namespace `[[HasProperty]]`
    /// and `[[OwnPropertyKeys]]` MOP forks.
    pub(crate) fn module_namespace_export_names(&self, ns_obj: JsObject) -> Vec<String> {
        let Some(url) = crate::object::module_namespace_url(ns_obj, &self.gc_heap) else {
            return Vec::new();
        };
        if let Some(table) = self.module_resolved_exports.get(&url) {
            return table.keys().cloned().collect();
        }
        match crate::object::module_namespace_env(ns_obj, &self.gc_heap) {
            Some(env) => crate::object::module_namespace_sorted_string_keys(env, &self.gc_heap),
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
#[path = "modules/namespace_tests.rs"]
mod namespace_tests;
