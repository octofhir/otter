//! Top-level execution drivers: `run`, microtask drain, dispatch entry.
//!
//! # Contents
//! `run`/`run_inner`, pinned and reclaimable module linking, between-turn code
//! reclamation, GC-heap accessors and `force_gc`, microtask drain (with
//! per-task origin contexts) and capability settlement, and the
//! publication of script entries to a rooted trampoline turn.
//!
//! # Invariants
//! Heap-owned roots include pending jobs and native frames between turns.
//! A single host step runs one FIFO record under the same root and budget
//! guards. Only a full checkpoint processes end-of-turn rejections.
//! Each ordinary microtask publishes one activation stack for native or
//! bytecode execution. The trampoline restores its physical caller on return.
//! Async reaction result promises remain in traced anchors across parking and
//! downstream settlement.
//! The call dispatcher owns frame resumption, async result creation and exception
//! delivery. Script entries consume the returned promise across a job checkpoint.
//! CodeSpace admits chunks. The interpreter interns their names and publishes
//! new function IDs in their creation realm. A lazy body reuses its record's
//! entry and realm. Only its nested functions introduce new entries.
//! No moving-GC handle is stored in function metadata.
//! Candidate source bodies, actual splices and generations with potentially
//! source-owning heap roots retire before collection. Independent generations
//! remain installed; weak observations cannot keep a dead chunk alive.
//! Pending compiler jobs are cancelled before candidate selection. Their source
//! leases survive until terminal acknowledgement, so an active worker can
//! postpone reclamation but cannot read a detached chunk or publish orphan code.
//! Dynamic-code reclamation runs only with no active native/materialized
//! activation, completes a full collection, retires generated code, and only
//! then tombstones a payload proven free of ids and retained contexts.
//! Successful payload eviction purges function-, chunk- and constant-keyed
//! caches across active and parked realms. Constructor pairs retire when either
//! function is evicted; shared shape/argument-count caches retain their owners.
#![allow(unused_imports)]
use crate::*;

impl Interpreter {
    #[inline]
    pub(crate) fn code_space(&self) -> &std::sync::Arc<crate::code_space::CodeSpace> {
        crate::gc_trace::HeapRoots::of(&self.gc_heap).code_space()
    }

    /// Change the namespace used for linking and the collector's weak
    /// property tables together, including when running a foreign entry.
    pub(crate) fn adopt_code_space(
        &mut self,
        space: &std::sync::Arc<crate::code_space::CodeSpace>,
    ) {
        // Retained bytes only decrease on eviction or space replacement.
        // Sample before either, including lazy bodies linked since the last turn.
        self.code_eviction_stats = self.code_eviction_stats();
        self.clear_source_owners();
        self.gc_heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>()
            .compiler
            .as_mut()
            .expect("installed code space")
            .code_space
            .clone_from(space);
    }

    /// Default retained-byte high-water mark for reclaimable dynamic code.
    pub const DEFAULT_CODE_EVICTION_HIGH_WATER_BYTES: u64 = 16 * 1024 * 1024;

    /// Code chunks ever linked into this isolate's code space: each script,
    /// eval body, module graph and lazily compiled function body is one.
    #[must_use]
    pub fn linked_code_chunks(&self) -> usize {
        self.code_space().chunk_count()
    }

    /// Current code-chunk reclamation counters.
    #[must_use]
    pub fn code_eviction_stats(&self) -> CodeEvictionStats {
        let mut stats = self.code_eviction_stats;
        stats.retained_bytes = self.code_space().evictable_retained_bytes();
        stats.peak_retained_bytes = stats.peak_retained_bytes.max(stats.retained_bytes);
        stats
    }

    /// Configure the byte high-water mark checked at between-turn entry.
    pub fn set_code_eviction_high_water_bytes(&mut self, bytes: u64) {
        self.code_eviction_high_water_bytes = bytes;
        self.code_eviction_trigger_bytes = bytes;
    }

    /// The between-turn check. A census costs a full collection and a walk
    /// of the whole heap, and one that finds the retained code live frees
    /// nothing; so after a census the next is due only once the retained
    /// bytes have grown by half again, the way a heap's limit grows after a
    /// collection. Without that, an embedder whose live dynamic code is past
    /// the mark — a page with many `eval`ed or imported chunks — pays both on
    /// every turn it runs.
    fn reclaim_dynamic_code_between_turns(&mut self) -> Result<(), otter_gc::OutOfMemory> {
        if self.code_space().evictable_retained_bytes() <= self.code_eviction_trigger_bytes {
            return Ok(());
        }
        self.reclaim_dynamic_code()?;
        let retained = self.code_space().evictable_retained_bytes();
        self.code_eviction_trigger_bytes = self
            .code_eviction_high_water_bytes
            .max(retained.saturating_add(retained / 2));
        Ok(())
    }

    /// Run a full-GC liveness census and reclaim dead dynamic chunks until the
    /// configured retained-byte target is met.
    pub fn reclaim_dynamic_code(&mut self) -> Result<(), otter_gc::OutOfMemory> {
        self.reclaim_dynamic_code_to(self.code_eviction_high_water_bytes)
    }

    fn reclaim_dynamic_code_to(&mut self, target_bytes: u64) -> Result<(), otter_gc::OutOfMemory> {
        // Retain only owners explicitly leased by live users during a census.
        self.clear_source_owners();
        self.code_eviction_stats = self.code_eviction_stats();
        let mut retained = self.code_eviction_stats.retained_bytes;
        if retained <= target_bytes {
            return Ok(());
        }
        debug_assert_eq!(self.sync_reentry_depth, 0);
        debug_assert!(!self.jit_has_native_frames());

        self.jit_compile_queue_mut().cancel_all();
        // Queued ACKs release their source leases before candidate selection;
        // active workers retain theirs until a later acknowledgement/poll.
        self.install_finished_optimized_compiles();

        self.code_eviction_stats.census_passes =
            self.code_eviction_stats.census_passes.saturating_add(1);
        self.retire_jit_for_code_eviction(&self.code_space().eviction_candidates());
        self.force_gc_with_trigger(otter_gc::GcPauseTrigger::CodeReclamation)?;
        let candidates = self.code_space().eviction_candidates();
        // A worker may have acknowledged cancellation during collection,
        // making another leased source eligible after the first pass. Retire
        // the whole set once, rather than rescanning generations per chunk.
        self.retire_jit_for_code_eviction(&candidates);
        let mut evicted = Vec::new();
        for (candidate, live) in crate::code_liveness::census_candidate_ids(self, &candidates) {
            if retained <= target_bytes {
                break;
            }
            if live {
                self.code_eviction_stats.live_id_skips =
                    self.code_eviction_stats.live_id_skips.saturating_add(1);
                continue;
            }
            if let crate::code_space::ChunkEvictionResult::Evicted { retained_bytes } =
                self.code_space().evict_candidate(candidate)
            {
                evicted.push(candidate);
                retained = retained.saturating_sub(retained_bytes);
                self.code_eviction_stats.evicted_chunks =
                    self.code_eviction_stats.evicted_chunks.saturating_add(1);
                self.code_eviction_stats.evicted_bytes = self
                    .code_eviction_stats
                    .evicted_bytes
                    .saturating_add(retained_bytes);
            }
        }
        if !evicted.is_empty() {
            self.purge_chunk_side_tables(&evicted);
        }
        self.code_eviction_stats.retained_bytes = self.code_space().evictable_retained_bytes();
        if self.code_eviction_stats.retained_bytes > target_bytes {
            self.jit_compile_queue_mut()
                .mark_cancelled_for_reclamation_retry();
        }
        Ok(())
    }

    fn retire_jit_for_code_eviction(
        &mut self,
        candidates: &[crate::code_space::ChunkEvictionCandidate],
    ) {
        let affected = self
            .jit_code_registry
            .invalidate_for_code_reclamation(candidates);
        self.jit_runtime_stats.caller_invalidations = self
            .jit_runtime_stats
            .caller_invalidations
            .saturating_add(affected.len() as u64);
        self.discard_invalidated_jit_state(&affected);
        // Invalid roots remain strong until physical retirement. Drop map and
        // cache owners first, while no native activation can borrow the code.
        self.retire_unreferenced_jit_code();
    }

    /// Forget everything keyed by a function, module or IC site of the
    /// `evicted` chunks, in one pass over each table for the whole set.
    fn purge_chunk_side_tables(&mut self, evicted: &[crate::code_space::ChunkEvictionCandidate]) {
        let ranges = crate::constructor_layout::EvictedRanges::new(evicted);
        let outside = |function_id: &u32| !ranges.contains(*function_id);
        let bases: rustc_hash::FxHashSet<u32> = evicted
            .iter()
            .map(|candidate| candidate.function_base)
            .collect();
        let identities: rustc_hash::FxHashSet<usize> = evicted
            .iter()
            .map(|candidate| candidate.module_identity)
            .collect();
        self.literal_cells_mut().remove_sources(&identities);
        self.array_boilerplates_mut()
            .retain(|(identity, _), _| !identities.contains(identity));
        self.regexp_literals_mut()
            .retain(|(identity, _), _| !identities.contains(identity));
        self.constructor_plans_mut().retain_functions(outside);
        self.object_literal_layouts_mut()
            .retain(|(id, _), _| outside(id));
        self.prune_constructor_layouts_for_evicted(&ranges);
        let purge_realm = |realm: &mut crate::gc_trace::RealmCache| {
            realm
                .template_objects
                .retain(|(base, _), _| !bases.contains(base));
            realm.global_bindings.retain_functions(outside);
        };
        purge_realm(&mut self.cached_roots_mut().realm);
        for realm in self.parked_realms_mut() {
            purge_realm(&mut realm.cached);
        }
        self.function_realm_ids_mut().retain(|id, _| outside(id));
        self.cached_roots_mut()
            .function_user_props
            .retain(|id, _| outside(id));
        self.cached_roots_mut()
            .function_prototype_overrides
            .retain(|id, _| outside(id));
        self.cached_roots_mut()
            .function_prototype_slots
            .retain(|id, _| outside(id));
        self.function_non_extensible.retain(outside);
        self.function_deleted_metadata.retain(|(id, _)| outside(id));
        self.jit_optimized_exit_profiles_mut()
            .retain(|(id, _, _), _| outside(id));
        self.jit_parameter_widening_mut()
            .retain(|id, _| outside(id));
        self.jit_entry_bail_counts.retain(|id, _| outside(id));
        self.jit_osr_disabled.retain(|(id, _)| outside(id));
        self.jit_optimized_declined_epoch
            .retain(|id, _| outside(id));
        self.optimizing_tier_policy
            .evict_functions(|function_id| ranges.contains(function_id));
        for candidate in evicted {
            self.method_feedback_mut().evict_site_range(
                candidate.property_ic_site_base,
                candidate.property_ic_site_end,
            );
        }
    }

    /// Borrow the per-isolate GC heap (read-only).
    #[must_use]
    pub fn gc_heap(&self) -> &otter_gc::GcHeap {
        &self.gc_heap
    }

    /// Mutable borrow of the per-isolate GC heap.
    #[must_use]
    pub fn gc_heap_mut(&mut self) -> &mut otter_gc::GcHeap {
        &mut self.gc_heap
    }

    /// Snapshot aggregate collector counters without exposing mutable heap
    /// authority to diagnostics and benchmark clients.
    #[must_use]
    pub fn gc_stats_snapshot(&mut self) -> otter_gc::GcStats {
        self.gc_heap.gc_stats().clone()
    }

    /// `pub(crate)` alias used by [`crate::runtime_cx::RuntimeTurn`]
    /// to forward the heap borrow without rebinding through a
    /// public method. Tracks the explicit-context migration in
    /// runtime-turn boundary.
    #[must_use]
    pub(crate) fn gc_heap_for_cx(&self) -> &otter_gc::GcHeap {
        &self.gc_heap
    }

    /// `pub(crate)` mutable alias — see [`Self::gc_heap_for_cx`].
    #[must_use]
    pub(crate) fn gc_heap_for_cx_mut(&mut self) -> &mut otter_gc::GcHeap {
        &mut self.gc_heap
    }

    /// Force a full GC cycle using the same heap-owned roots as allocation.
    ///
    /// **Debug / test only** — production embedders let the GC
    /// trigger itself.
    pub fn force_gc(&mut self) -> Result<(), otter_gc::OutOfMemory> {
        self.force_gc_with_trigger(otter_gc::GcPauseTrigger::Explicit)
    }

    /// One rooted full-collection owner for explicit and code-reclamation entry.
    fn force_gc_with_trigger(
        &mut self,
        trigger: otter_gc::GcPauseTrigger,
    ) -> Result<(), otter_gc::OutOfMemory> {
        let mut noop = |_visitor: &mut otter_gc::BodyTracer<'_>| {};
        self.gc_heap.collect_full_observed(
            &mut noop,
            trigger,
            otter_gc::FullGcGoal::ReleaseMemory,
        )?;
        self.enqueue_finalization_cleanup();
        Ok(())
    }

    /// Turn finalization cells emptied by any collection since the last
    /// checkpoint into `FinalizationCallback` microtasks.
    ///
    /// Runs at job checkpoints and after explicit collections. The removed
    /// cells' callbacks and held values move straight into the traced
    /// microtask queue with no allocation in between.
    pub(crate) fn enqueue_finalization_cleanup(&mut self) {
        for job in crate::weak_refs::take_finalization_jobs(&mut self.gc_heap) {
            let mut args = SmallVec::new();
            args.push(job.held_value);
            self.microtasks_mut().enqueue(Microtask {
                callee: job.cleanup_callback,
                this_value: Value::undefined(),
                args,
                context: job.context,
                realm_id: job.realm_id,
                result_capability: None,
                kind: MicrotaskKind::FinalizationCallback,
                async_context: job.async_context,
            });
        }
    }

    /// Link a freshly compiled module into this interpreter's code
    /// space. Rebases the module's function ids onto the global id
    /// space so function values created by this chunk stay callable
    /// after they escape to frames executing other chunks (the
    /// `eval` / `new Function` / dynamic-import escape paths), and
    /// resolves the chunk's string constants to this isolate's global
    /// property-name atoms.
    ///
    /// # Errors
    /// Returns [`crate::BytecodeLinkError`] before publishing any code when the
    /// module is malformed or the interpreter-wide id space is exhausted.
    pub fn link_module(
        &mut self,
        module: otter_bytecode::BytecodeModule,
        sources: crate::source_registry::SourceRegistry,
    ) -> Result<ExecutionContext, crate::BytecodeLinkError> {
        let context = self
            .code_space()
            .link_module(module, sources, &self.resource_account)?;
        Ok(self.finish_linked_module(context))
    }

    /// Link an eval or on-demand module chunk that may be reclaimed after a
    /// between-turn liveness census proves its ids and payload unreachable.
    pub fn link_evictable_module(
        &mut self,
        module: otter_bytecode::BytecodeModule,
        sources: crate::source_registry::SourceRegistry,
    ) -> Result<ExecutionContext, crate::BytecodeLinkError> {
        let context =
            self.code_space()
                .link_evictable_module(module, sources, &self.resource_account)?;
        Ok(self.finish_linked_module(context))
    }

    /// [`Self::link_evictable_module`] for a module whose verification the
    /// host already holds: its wordcode is not inspected again.
    pub fn link_evictable_verified_module(
        &mut self,
        module: otter_bytecode::VerifiedBytecodeModule,
        sources: crate::source_registry::SourceRegistry,
    ) -> Result<ExecutionContext, crate::BytecodeLinkError> {
        let context = self.code_space().link_evictable_verified_module(
            module,
            sources,
            &self.resource_account,
        )?;
        Ok(self.finish_linked_module(context))
    }

    /// Link a decoded or cached module while retaining its mandatory
    /// verification proof through code-space rebasing and executable building.
    ///
    /// # Errors
    /// Returns [`crate::BytecodeLinkError`] before publishing any code when the
    /// interpreter-wide id space is exhausted or the retained proof cannot be
    /// rebased.
    pub fn link_verified_module(
        &mut self,
        module: otter_bytecode::VerifiedBytecodeModule,
        sources: crate::source_registry::SourceRegistry,
    ) -> Result<ExecutionContext, crate::BytecodeLinkError> {
        let context =
            self.code_space()
                .link_verified_module(module, sources, &self.resource_account)?;
        Ok(self.finish_linked_module(context))
    }

    /// Publish one admitted chunk before it can be entered or forwarded to.
    /// An alias replaces the original entry's layout, never its identity.
    pub(crate) fn finish_linked_module(&mut self, context: ExecutionContext) -> ExecutionContext {
        context.resolve_atoms(crate::isolate_names::names_mut(&mut self.gc_heap));
        let functions = context.linked_functions();
        let (realm, fresh) = match context.executable_module().alias() {
            Some(alias) => {
                let (body, nested) = functions.split_first().expect("verified lazy body");
                self.jit_code_registry
                    .relink_lazy_body(alias, crate::code_space::FunctionHeader::of(body));
                (self.function_realm_id(alias), nested)
            }
            None => (self.active_realm_id, functions),
        };
        if fresh.is_empty() {
            return context;
        }
        if realm == 0 {
            self.jit_code_registry.link_functions(fresh, realm);
        } else {
            // Borrow only the realm table so that the same iterator publishes
            // the entry cells and their non-default realm in one pass.
            let roots = self
                .gc_heap
                .isolate_roots_mut::<crate::gc_trace::HeapRoots>();
            let mut realms = self
                .compile_shared
                .function_realm_ids
                .get_mut(&mut roots.mutator);
            self.jit_code_registry.link_functions(
                fresh.iter().inspect(|function| {
                    realms.insert(function.id, realm);
                }),
                realm,
            );
        }
        context
    }

    /// Execute `<main>` of `module` and return its completion value.
    ///
    /// # Errors
    /// Returns [`RunError`] (a `VmError` plus a stack-frame
    /// snapshot) on bytecode malformation, type mismatch, OOM,
    /// interrupt, or stack overflow.
    pub fn run(&mut self, context: &ExecutionContext) -> Result<Value, RunError> {
        // Adopt the entry chunk's code space so chunks linked during
        // this run (eval / new Function bodies) land in the same
        // function-id space as the running script. No-op for contexts
        // produced by `link_module`.
        //
        // The adopted chunks' property-name atoms were minted by whatever
        // interner linked them, which is not this isolate's. Re-resolve the
        // whole space so every atom id this run compares — against shape
        // nodes, IC guards, transition records — comes from this isolate.
        if !std::sync::Arc::ptr_eq(self.code_space(), context.space()) {
            self.jit_compile_queue_mut().cancel_all();
            self.adopt_code_space(context.space());
            context
                .space()
                .resolve_atoms(crate::isolate_names::names_mut(&mut self.gc_heap));
            for function in context.linked_functions() {
                let realm_id = self.function_realm_id(function.id);
                self.jit_code_registry.link_function(function, realm_id);
            }
        }
        // Retain the explicit realm host-script context. Queued jobs never
        // consult this field: they carry source admission or resolve their own
        // bytecode FunctionID through CodeSpace.
        self.realm_context = Some(context.clone());
        if let Err(error) = self.reclaim_dynamic_code_between_turns() {
            return Err(RunError {
                error: crate::oom_to_vm(error),
                frames: Vec::new(),
                detail: self.take_error_detail(),
            });
        }
        let _ = self.take_pending_uncaught_throw();
        self.clear_throw_provenance();
        match self.run_inner(context) {
            Ok(v) => Ok(v),
            Err((error, frames)) => Err(RunError {
                error,
                frames,
                detail: self.take_error_detail(),
            }),
        }
    }

    /// Drain record-owned jobs until quiescent. An escaping failure stops this
    /// checkpoint; remaining jobs stay traced for a deliberate later turn.
    pub fn drain_microtasks(
        &mut self,
        mut report: impl FnMut(&mut NativeCtx<'_>, &RunError) -> Result<bool, NativeError>,
    ) -> Result<(), RunError> {
        self.with_microtask_drain(false, &mut report).map(|_| ())
    }

    /// Consume at most one queued job, leaving checkpoint effects pending.
    /// Returns false for an empty queue or a nested drain.
    ///
    /// # Errors
    /// Propagates the same failures as [`Self::drain_microtasks`].
    pub fn run_one_microtask(
        &mut self,
        mut report: impl FnMut(&mut NativeCtx<'_>, &RunError) -> Result<bool, NativeError>,
    ) -> Result<bool, RunError> {
        self.with_microtask_drain(true, &mut report)
    }

    fn with_microtask_drain(
        &mut self,
        single: bool,
        report: &mut impl FnMut(&mut NativeCtx<'_>, &RunError) -> Result<bool, NativeError>,
    ) -> Result<bool, RunError> {
        let admitted = if single {
            self.microtasks_mut().begin_step()
        } else {
            self.microtasks_mut().begin_drain().is_some()
        };
        if !admitted {
            return Ok(false);
        }
        self.with_work_budget_turn(|vm| {
            let result = if single {
                vm.work_budget_stats.record_microtask_drain_started();
                vm.drain_in_flight(report)
            } else {
                vm.drain_microtasks_inner(report)
            };
            vm.microtasks_mut().end_drain();
            result.map(|()| true)
        })
    }

    pub(crate) fn drain_microtasks_inner(
        &mut self,
        report: &mut impl FnMut(&mut NativeCtx<'_>, &RunError) -> Result<bool, NativeError>,
    ) -> Result<(), RunError> {
        loop {
            self.enqueue_finalization_cleanup();
            self.drain_microtask_generations_inner(report)?;
            self.run_all_promise_rejection_checkpoints(report)?;
            if !self.microtasks().has_any_pending() {
                return Ok(());
            }
        }
    }

    fn drain_microtask_generations_inner(
        &mut self,
        report: &mut impl FnMut(&mut NativeCtx<'_>, &RunError) -> Result<bool, NativeError>,
    ) -> Result<(), RunError> {
        self.work_budget_stats.record_microtask_drain_started();
        loop {
            if !self.microtasks().has_in_flight() {
                if !self.microtasks().has_pending_sync() {
                    return Ok(());
                }
                self.microtasks_mut().next_generation();
            }
            // Waiting jobs stay in the queue's traced owner through every
            // budget checkpoint and every predecessor's collecting call.
            self.drain_in_flight(report)?;
            if !self.microtasks().has_any_pending() {
                return Ok(());
            }
        }
    }

    fn drain_in_flight(
        &mut self,
        report: &mut impl FnMut(&mut NativeCtx<'_>, &RunError) -> Result<bool, NativeError>,
    ) -> Result<(), RunError> {
        while self.microtasks().has_in_flight() {
            if let Err(error) = self.enforce_work_budget_checkpoint() {
                return Err(RunError {
                    error,
                    frames: Vec::new(),
                    detail: self.take_error_detail(),
                });
            }
            let task = self
                .microtasks_mut()
                .next_in_flight()
                .expect("checked queued job");
            if !self.job_realm_is_live(task.realm_id) {
                // Dropping the existing record releases its parked state
                // and source lease. Disposed jobs do not settle or reenter.
                continue;
            }
            self.work_budget_stats.record_microtask_executed();
            let realm_id = task.realm_id;
            let outcome = self.with_handle_scope(|vm, scope| {
                let ambient = vm.async_context();
                let ambient = vm.scoped_value(scope, ambient);
                vm.set_async_context(task.async_context);
                // Capture RunError and its source diagnostics inside the
                // owning realm; the realm boundary itself carries VmError.
                let outcome = vm.with_host_realm_id(realm_id, |vm| {
                    let context = task.context.clone();
                    let outcome = vm.invoke_microtask(context.as_ref(), task);
                    Ok(match outcome {
                        Ok(()) => Ok(()),
                        Err(error) => vm.report_microtask_failure(context.as_ref(), error, report),
                    })
                });
                vm.set_async_context(vm.escape_scoped(ambient));
                match outcome {
                    Ok(outcome) => outcome,
                    Err(error) => Err(RunError {
                        error,
                        frames: Vec::new(),
                        detail: vm.take_error_detail(),
                    }),
                }
            });
            outcome?;
        }
        Ok(())
    }

    /// Offer one catchable failure before restoring its job realm/async
    /// context. Fatal/control and escaping allocation failure never invoke a
    /// reporter. The original exception is a scoped root throughout reporter
    /// allocation; owned diagnostics return unchanged on an unhandled throw or
    /// catchable reporter failure. An actual fatal reporter failure replaces
    /// it with its own cause and provenance.
    pub(crate) fn report_microtask_failure(
        &mut self,
        context: Option<&ExecutionContext>,
        error: RunError,
        report: &mut impl FnMut(&mut NativeCtx<'_>, &RunError) -> Result<bool, NativeError>,
    ) -> Result<(), RunError> {
        if error.error.is_fatal() || matches!(error.error, VmError::OutOfMemory { .. }) {
            return Err(error);
        }
        self.with_handle_scope(|vm, scope| {
            let thrown = vm
                .take_pending_uncaught_throw()
                .map(|value| vm.scoped_value(scope, value));
            let from_rejection = vm.take_uncaught_from_promise_rejection();
            if let Some(thrown) = thrown {
                vm.set_pending_uncaught_throw(vm.escape_scoped(thrown));
            }
            vm.uncaught_from_promise_rejection = from_rejection;
            let outcome =
                NativeCtx::with_host_context(vm, NativeCallInfo::default_call(), context, |ctx| {
                    report(ctx, &error)
                });
            match outcome {
                Ok(true) => {
                    let _ = vm.take_pending_uncaught_throw();
                    let _ = vm.take_error_detail();
                    vm.clear_throw_provenance();
                    vm.uncaught_from_promise_rejection = false;
                    return Ok(());
                }
                Err(native) => {
                    if native.is_fatal() || matches!(native, NativeError::OutOfMemory { .. }) {
                        // A fatal reporter does not throw the original job
                        // exception. Its owned imported failure installs its
                        // own diagnostics at the canonical projection.
                        let _ = vm.take_pending_uncaught_throw();
                        vm.uncaught_from_promise_rejection = false;
                    }
                    let cause = crate::native_to_vm_error(vm, native);
                    if cause.is_fatal() || matches!(cause, VmError::OutOfMemory { .. }) {
                        return Err(RunError {
                            error: cause,
                            frames: vm.take_uncaught_frames(),
                            detail: vm.take_error_detail(),
                        });
                    }
                }
                Ok(false) => {}
            }
            // Declining the report or throwing another catchable error leaves
            // the original job failure authoritative. Reload it after any GC.
            let _ = vm.take_pending_uncaught_throw();
            if let Some(thrown) = thrown {
                vm.set_pending_uncaught_throw(vm.escape_scoped(thrown));
            }
            *vm.pending_error_detail.borrow_mut() = error.detail.clone();
            vm.set_uncaught_frames(error.frames.clone());
            vm.uncaught_from_promise_rejection = from_rejection;
            Err(error)
        })
    }

    /// Ordinary jobs open a rooted turn. Async jobs restore their parked frame.
    pub(crate) fn invoke_microtask(
        &mut self,
        context: Option<&ExecutionContext>,
        task: Microtask,
    ) -> Result<(), RunError> {
        // Reaction-mode rejection forwarding (§27.2.1.3.2) reads the
        // abrupt completion's [[Value]] from `pending_uncaught_throw`
        // after the reaction returns. Clear any stale payload
        // carried over from a prior microtask so we cannot read a
        // foreign reaction's value into this one.
        let _ = self.take_pending_uncaught_throw();
        self.clear_throw_provenance();
        self.uncaught_from_promise_rejection = false;
        let _ = self.take_error_detail();
        // Async-resume tasks bypass callee resolution entirely:
        // the parked frame replaces a fresh callee invocation,
        // so route them to `run_async_resume` directly.
        if let MicrotaskKind::AsyncResume {
            frame,
            cold,
            await_dst,
            fulfilled,
        } = task.kind
        {
            let value = task.args.into_iter().next().unwrap_or(Value::undefined());
            let context = self
                .function_context(context, frame.header.function_id)
                .map_err(RunError::bare)?;
            return self.run_async_resume(&context, frame, cold, await_dst, fulfilled, value);
        }
        // No GC between dequeue and dispatch. The activation owns the call
        // operands once staged. Only the downstream capability must survive
        // the call and any later allocation while converting a thrown error.
        let mut stack = ActivationStack::new();
        self.with_runtime_turn(&mut stack, |turn| {
            let (vm, stack) = turn.into_parts();
            vm.invoke_microtask_rooted(context, task, stack)
        })
    }

    /// Pass-through and thenable jobs transfer their operands immediately.
    /// A reaction handler can run arbitrary JS before downstream settlement.
    fn invoke_microtask_rooted(
        &mut self,
        context: Option<&ExecutionContext>,
        task: Microtask,
        stack: &mut ActivationStack,
    ) -> Result<(), RunError> {
        let callee = task.callee;
        let this_value = task.this_value;
        let args: SmallVec<[Value; 8]> = task.args.into_iter().collect();
        let argument = args.first().copied().unwrap_or(Value::UNDEFINED);
        match task.kind {
            MicrotaskKind::AsyncResume { .. } => {
                return Err(RunError::bare(VmError::InvalidOperand));
            }
            MicrotaskKind::Call | MicrotaskKind::FinalizationCallback => {}
            MicrotaskKind::PassThrough { fulfilled } => {
                let outcome = if fulfilled {
                    Ok(argument)
                } else {
                    Err(argument)
                };
                return self.settle_microtask_capability(
                    context,
                    stack,
                    task.result_capability,
                    outcome,
                );
            }
            MicrotaskKind::ResolveThenable => {
                return crate::promise_dispatch::run_resolve_thenable_job(
                    self, stack, context, argument, this_value, callee,
                )
                .map_err(|error| RunError {
                    error,
                    frames: self.take_uncaught_frames_or_snapshot(context),
                    detail: self.take_error_detail(),
                });
            }
        }
        self.with_handle_scope(|vm, scope| {
            let capability = task
                .result_capability
                .as_ref()
                .map(|cap| promise_dispatch::CapabilityHandles::park(vm, scope, cap));
            let reload = |vm: &Interpreter| capability.map(|handles| handles.current(vm));
            match vm.run_callable_sync_rooted(stack, context, &callee, this_value, args) {
                Ok(value) => vm.settle_microtask_capability(context, stack, reload(vm), Ok(value)),
                Err(error) => {
                    if capability.is_some()
                        && !error.is_fatal()
                        && !matches!(error, VmError::OutOfMemory { .. })
                    {
                        // §27.2.1.3.2 step 1.f.iii: the rejection carries the
                        // original thrown value when one was preserved.
                        let reason = vm
                            .vm_error_to_throwable_with_stack_roots(context, stack, &error)
                            .map_err(|error| RunError {
                                error,
                                frames: vm.take_uncaught_frames_or_snapshot(context),
                                detail: vm.take_error_detail(),
                            })?;
                        vm.settle_microtask_capability(context, stack, reload(vm), Err(reason))
                    } else {
                        let frames = vm.take_uncaught_frames_or_snapshot(context);
                        Err(RunError {
                            error,
                            frames,
                            detail: vm.take_error_detail(),
                        })
                    }
                }
            }
        })
    }

    /// Resolve / reject the downstream promise that a reaction
    /// job belongs to. No-op when `cap` is `None` (plain
    /// `queueMicrotask` callbacks).
    pub(crate) fn settle_microtask_capability(
        &mut self,
        context: Option<&ExecutionContext>,
        stack: &mut ActivationStack,
        cap: Option<PromiseCapability>,
        outcome: Result<Value, Value>,
    ) -> Result<(), RunError> {
        let Some(cap) = cap else {
            return Ok(());
        };
        if cap.is_bare() {
            let promise = cap
                .promise
                .as_promise()
                .ok_or_else(|| RunError::bare(VmError::InvalidOperand))?;
            let settled = match outcome {
                Ok(value) => {
                    crate::promise_dispatch::resolve_promise(self, stack, promise, value, context)
                }
                Err(reason) => {
                    crate::promise_dispatch::reject_promise(self, promise, reason, context);
                    Ok(())
                }
            };
            return settled.map_err(|error| RunError {
                error,
                frames: self.take_uncaught_frames_or_snapshot(context),
                detail: self.take_error_detail(),
            });
        }
        let (callee, args): (Value, SmallVec<[Value; 8]>) = match outcome {
            Ok(v) => (cap.resolve, smallvec::smallvec![v]),
            Err(reason) => (cap.reject, smallvec::smallvec![reason]),
        };
        // §27.2.2.1 PromiseReactionJob step 2 — the capability's resolve /
        // reject runs INSIDE this job, so the downstream settles before any
        // job that was already queued behind this one. A deferred call here
        // adds an observable tick and reorders `Promise.race` winners.
        self.run_callable_sync_rooted(stack, context, &callee, Value::undefined(), args)
            .map(|_| ())
            .map_err(|error| RunError {
                error,
                frames: self.take_uncaught_frames_or_snapshot(context),
                detail: self.take_error_detail(),
            })
    }

    /// The SELF closure a compiled `<main>` runs as, over `context` (the
    /// caller's innermost context for a direct eval, `undefined` otherwise).
    pub(crate) fn main_self_closure(
        &mut self,
        source: &ExecutionContext,
        main_id: u32,
        context: Value,
    ) -> Result<Value, VmError> {
        // The context rides in the pending closure body.
        let closure =
            crate::closure::alloc_closure(&mut self.gc_heap, main_id, context, None, None)
                .map_err(crate::oom_to_vm)?;
        self.note_closure_context(source, closure);
        Ok(Value::closure(closure))
    }

    /// Global script and indirect eval bind globalThis even for strict
    /// code. Only a module has undefined top-level this.
    pub(crate) fn script_entry(
        &mut self,
        context: &ExecutionContext,
        main: &CodeBlock,
    ) -> Result<PreparedCall, VmError> {
        let callee = self.main_self_closure(context, main.id, Value::undefined())?;
        let receiver = if main.is_module {
            Value::undefined()
        } else {
            Value::object(self.global_this())
        };
        Ok(PreparedCall::for_code_block(main, None, callee, receiver))
    }

    /// Enter a fresh body on the caller's published stack. The trampoline
    /// owns input release after publication and restores the caller's floor.
    pub(crate) fn run_nested_entry(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        entry: PreparedCall,
    ) -> Result<Value, VmError> {
        stack.push(entry);
        self.execute_prepared_call(Some(context), stack)
    }

    /// Internal driver. Pulls the snapshot capture out of the
    /// dispatch loop so the hot path remains allocation-free; the
    /// snapshot is built only when a `VmError` actually escapes.
    pub(crate) fn run_inner(
        &mut self,
        context: &ExecutionContext,
    ) -> Result<Value, (VmError, Vec<StackFrameSnapshot>)> {
        let main = context.exec_main();
        let mut stack: ActivationStack = ActivationStack::new();
        let entry = self
            .script_entry(context, main)
            .map_err(|err| (err, Vec::new()))?;
        stack.push(entry);
        let value = self
            .with_runtime_turn(&mut stack, |turn| {
                let (vm, stack) = turn.into_parts();
                vm.execute_prepared_call(Some(context), stack)
            })
            .map_err(|err| (err, self.take_uncaught_frames_or_snapshot(Some(context))))?;
        if main.is_async {
            self.finish_async_entry(value)
        } else {
            Ok(value)
        }
    }

    /// The activation has already left the stack. Keep its result across
    /// the top-level await checkpoint, including synchronous settlement.
    pub(crate) fn finish_async_entry(
        &mut self,
        value: Value,
    ) -> Result<Value, (VmError, Vec<StackFrameSnapshot>)> {
        self.with_handle_scope(|vm, scope| {
            let entry = vm.scoped_value(scope, value);
            if let Err(err) = vm.drain_microtasks(|_, _| Ok(false)) {
                *vm.pending_error_detail.borrow_mut() = err.detail;
                return Err((err.error, err.frames));
            }
            let promise = vm
                .escape_scoped(entry)
                .as_promise()
                .ok_or_else(|| (VmError::InvalidOperand, Vec::new()))?;
            match promise.state(&vm.gc_heap) {
                crate::promise::PromiseState::Fulfilled(value) => Ok(value),
                crate::promise::PromiseState::Rejected(reason) => Err((
                    vm.err_uncaught((vm.render_thrown(&reason)).into()),
                    Vec::new(),
                )),
                crate::promise::PromiseState::Pending => Ok(Value::undefined()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::Interpreter;
    use crate::heap_read::CurrentPayload as _;
    use crate::jit::{JitExitProfile, JitParameterWidening};
    use crate::native_abi::{ExitAction, ExitReason};
    use crate::test_support::minimal_bytecode_module;
    use crate::{Value, activation_stack::ActivationStack};
    use otter_bytecode::{Constant, FunctionCodeBuilder, Op, Operand};

    #[test]
    fn chunk_eviction_purges_all_function_side_tables_only_in_its_function_range() {
        fn module(name: &str) -> otter_bytecode::BytecodeModule {
            let mut module = minimal_bytecode_module(name);
            module.constants = ["evictionLexical", "evictionObject"]
                .into_iter()
                .map(|name| Constant::String {
                    utf16: name.encode_utf16().collect(),
                })
                .collect();
            // An unreachable method site provides a real verified directory
            // address without invoking JavaScript or retaining a callable.
            let mut code = FunctionCodeBuilder::new();
            code.push(Op::ReturnUndefined, &[]);
            code.push(
                Op::CallMethodValue,
                &[
                    Operand::Register(0),
                    Operand::Register(0),
                    Operand::ConstIndex(1),
                    Operand::ConstIndex(0),
                ],
            );
            module.functions[0].code = code.finish();
            module
        }
        let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
        vm.create_host_realm().unwrap();
        vm.set_code_eviction_high_water_bytes(0);
        let before = vm
            .link_module(
                module("pinned-before.js"),
                crate::source_registry::SourceRegistry::default(),
            )
            .unwrap();
        let mut dynamic_module = module("dynamic.js");
        let mut second = dynamic_module.functions[0].clone();
        second.id = 1;
        second.name = "second".into();
        dynamic_module.functions.push(second);
        let dynamic = vm
            .link_evictable_module(
                dynamic_module,
                crate::source_registry::SourceRegistry::default(),
            )
            .unwrap();
        let after = vm
            .link_module(
                module("pinned-after.js"),
                crate::source_registry::SourceRegistry::default(),
            )
            .unwrap();
        let before_fid = before.function_base();
        let first_evicted = dynamic.function_base();
        let second_evicted = first_evicted + 1;
        let after_fid = after.function_base();
        assert_eq!(after_fid, second_evicted + 1);

        vm.declare_global_lex_value(&before, before_fid, 0, false)
            .unwrap();
        vm.init_global_lex_value(&before, before_fid, 0, Value::boolean(true))
            .unwrap();
        let mut stack = ActivationStack::new();
        vm.define_global_var_value(&before, &mut stack, before_fid, 1, Value::boolean(false))
            .unwrap();
        let mut global = vm.global_this();
        vm.migrate_slow_to_fast(&mut global);
        vm.cached_roots().realm.global_this.set(global);
        for name_idx in 0..=1 {
            vm.load_global_identifier(
                &mut stack,
                &before,
                before_fid,
                name_idx,
                otter_bytecode::opcode_schema::BindingMissing::Throw,
            )
            .unwrap();
        }
        let crate::global_ops::GlobalSlot::Lexical(lexical) = vm
            .cached_roots()
            .realm
            .global_bindings
            .get((before_fid, 0))
            .unwrap()
        else {
            panic!("lexical slot")
        };
        let (global_shape, global_slot) = vm
            .cached_roots()
            .realm
            .global_bindings
            .object((before_fid, 1))
            .unwrap();
        let layout = vm.object_layout(&["field"]).unwrap();
        let shape_id = layout.shape_id();
        let shape = vm
            .shape_runtime
            .handle_for_id(&vm.gc_heap, shape_id)
            .unwrap();
        // Argument counts and shape identities are shared cache domains, even
        // when their numeric value happens to lie in the evicted fid range.
        vm.cached_roots_mut().arguments_shape_cache.insert(
            (
                first_evicted,
                crate::arguments_object::ArgumentsShapeKind::new(false, false, true),
            ),
            shape,
        );

        let template = crate::array::alloc_array_old_for_fixture(&mut vm.gc_heap).unwrap();
        let mut method_sites = Vec::new();
        for context in [&before, &dynamic, &after] {
            vm.cached_roots_mut().realm.template_objects.insert(
                (context.function_base(), 0),
                crate::gc_trace::RootCell::new(template),
            );
            vm.parked_realms_mut()[0].cached.template_objects.insert(
                (context.function_base(), 0),
                crate::gc_trace::RootCell::new(template),
            );
            vm.literal_cells_mut()
                .insert(context.constant_cache_key(0), Value::undefined());
            vm.literal_cells_mut()
                .insert(context.constant_cache_key(1), Value::undefined());
            for site in context.property_ic_sites() {
                vm.saturate_method_site_feedback(site);
                vm.method_feedback_mut().install_method_ic(
                    site,
                    crate::method_ops::MethodCallIc {
                        proto_shape: shape_id,
                        proto_slot: 0,
                        target: crate::method_ops::Builtin::Collection(
                            crate::method_ops::CollectionFastOp::MapGet,
                        ),
                    },
                );
                method_sites.push((context.function_base(), site));
            }
        }
        let evicted_constants = [dynamic.constant_cache_key(0), dynamic.constant_cache_key(1)];

        for fid in [before_fid, first_evicted, second_evicted, after_fid] {
            // Default-realm linking omits the redundant zero entry. Seed its
            // equivalent explicit mapping so this range cleanup is exercised.
            let realm = vm.active_realm_id;
            vm.function_realm_ids_mut().insert(fid, realm);
            vm.jit_entry_bail_counts.insert(fid, fid + 12);
            vm.jit_osr_disabled.insert((fid, 8));
            vm.jit_optimized_declined_epoch.insert(fid, Some(fid + 14));
            vm.optimizing_tier_policy.begin_retraining(fid);
            for tier in [
                crate::tier_policy::CostedTier::Template,
                crate::tier_policy::CostedTier::Optimizing,
            ] {
                vm.optimizing_tier_policy.record_compile_attempt(fid, tier);
            }
            let init = crate::constructor_fast_path::for_fields(1);
            let field = crate::isolate_names::names(&vm.gc_heap).lookup("field");
            vm.publish_constructor_plan(
                fid,
                crate::object::shape_body::parent_of(shape),
                shape,
                &init,
                |_| Some(field),
            );
            assert!(vm.constructor_plans().has_receiver(fid, shape));
            vm.object_literal_layouts_mut().insert((fid, 0), shape);
            let install = |realm: &mut crate::gc_trace::RealmCache| {
                realm
                    .global_bindings
                    .record_lexical((fid, 0), usize::from(lexical));
                realm
                    .global_bindings
                    .record_object((fid, 1), global_shape, global_slot);
            };
            install(&mut vm.cached_roots_mut().realm);
            install(&mut vm.parked_realms_mut()[0].cached);
            let global = vm.global_this();
            vm.cached_roots_mut()
                .function_user_props
                .insert(fid, crate::gc_trace::RootCell::new(global));
            vm.cached_roots_mut()
                .function_prototype_overrides
                .insert(fid, crate::gc_trace::RootCell::new(Value::undefined()));
            vm.cached_roots_mut().function_prototype_slots.insert(
                fid,
                (crate::gc_trace::RootCell::new(Value::undefined()), false),
            );
            vm.function_non_extensible.insert(fid);
            vm.function_deleted_metadata.insert((fid, "name"));
            for (pc, reason) in [(0, ExitReason::ShapeGuard), (7, ExitReason::IdentityGuard)] {
                vm.jit_optimized_exit_profiles_mut().insert(
                    (fid, pc, reason),
                    JitExitProfile {
                        action: ExitAction::Recompile,
                        count: fid + pc + 1,
                        feedback_population: Some(fid + 2),
                    },
                );
            }
            vm.jit_parameter_widening_mut().insert(
                fid,
                vec![JitParameterWidening::Number, JitParameterWidening::Tagged].into(),
            );
        }
        let pairs = [
            (before_fid, after_fid),
            (after_fid, before_fid),
            (before_fid, first_evicted),
            (before_fid, second_evicted),
            (first_evicted, after_fid),
            (second_evicted, after_fid),
        ];
        for (base, target) in pairs {
            let prototype = vm.realm_intrinsics().object_prototype().unwrap();
            vm.constructor_layout_for_receiver(
                base,
                Value::function(target),
                Value::object(prototype),
                |_, _| 0,
            )
            .expect("actual new.target family");
        }
        let profiles_before = vm.jit_optimized_exit_profiles().clone();
        let widening_before = vm.jit_parameter_widening().clone();

        vm.reclaim_dynamic_code().unwrap();
        assert_eq!(vm.code_eviction_stats().evicted_chunks, 0);
        assert_eq!(*vm.jit_optimized_exit_profiles(), profiles_before);
        assert_eq!(*vm.jit_parameter_widening(), widening_before);
        assert_eq!(vm.object_literal_layouts().len(), 4);
        assert_eq!(
            vm.cached_roots().function_constructor_layouts.len(),
            4,
            "actual immediate targets own heads, and same-target base families form one list"
        );
        assert_eq!(
            vm.parked_realms()[0].cached.global_bindings.keys().count(),
            8
        );

        drop(dynamic);
        vm.reclaim_dynamic_code().unwrap();
        assert_eq!(vm.code_eviction_stats().evicted_chunks, 1);
        assert_eq!(vm.jit_optimized_exit_profiles().len(), 4);
        assert_eq!(vm.jit_parameter_widening().len(), 2);
        assert_eq!(vm.cached_roots().realm.template_objects.len(), 2);
        assert_eq!(vm.parked_realms()[0].cached.template_objects.len(), 2);
        assert_eq!(vm.literal_cells().len(), 4);
        assert!(!vm.literal_cells().contains_key(&evicted_constants[0]));
        assert!(!vm.literal_cells().contains_key(&evicted_constants[1]));
        macro_rules! outside_keys {
            ($map:expr, $expected:expr) => {
                assert_eq!(
                    $map.keys()
                        .copied()
                        .collect::<std::collections::HashSet<_>>(),
                    $expected
                        .into_iter()
                        .collect::<std::collections::HashSet<_>>()
                );
            };
        }
        let surviving = [before_fid, after_fid];
        outside_keys!(vm.jit_entry_bail_counts, surviving);
        outside_keys!(vm.jit_optimized_declined_epoch, surviving);
        let plans = vm.constructor_plans();
        let root = crate::object::shape_body::id_of(crate::object::shape_body::parent_of(shape));
        for fid in [before_fid, first_evicted, second_evicted, after_fid] {
            let retained = surviving.contains(&fid);
            assert_eq!(plans.layout(fid, root), retained.then_some((shape, 1)));
            assert_eq!(plans.has_receiver(fid, shape), retained);
        }
        outside_keys!(*vm.object_literal_layouts(), surviving.map(|fid| (fid, 0)));
        for realm in [&vm.cached_roots().realm, &vm.parked_realms()[0].cached] {
            outside_keys!(
                realm.global_bindings,
                surviving.into_iter().flat_map(|fid| [(fid, 0), (fid, 1)])
            );
        }
        outside_keys!(*vm.function_realm_ids(), surviving);
        outside_keys!(vm.cached_roots().function_user_props, surviving);
        outside_keys!(vm.cached_roots().function_prototype_overrides, surviving);
        outside_keys!(vm.cached_roots().function_prototype_slots, surviving);
        outside_keys!(vm.cached_roots().function_constructor_layouts, surviving);
        assert_eq!(
            vm.function_non_extensible
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            surviving.into()
        );
        assert_eq!(
            vm.function_deleted_metadata
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            surviving.map(|fid| (fid, "name")).into()
        );
        assert_eq!(
            vm.jit_osr_disabled
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            surviving.map(|fid| (fid, 8)).into()
        );
        assert!(vm.cached_roots().arguments_shape_cache.contains_key(&(
            first_evicted,
            crate::arguments_object::ArgumentsShapeKind::new(false, false, true),
        )));
        for (base, site) in method_sites {
            if base == first_evicted {
                assert!(vm.method_target_feedback(site).is_none());
                assert!(vm.method_feedback().method_ic(site).is_none());
            } else {
                assert!(vm.method_target_feedback_saturated(site));
                assert!(vm.method_feedback().method_ic(site).is_some());
            }
        }
        for fid in [first_evicted, second_evicted] {
            assert!(!vm.jit_parameter_widening().contains_key(&fid));
            assert!(
                !vm.jit_optimized_exit_profiles()
                    .keys()
                    .any(|(source_fid, _, _)| *source_fid == fid)
            );
            assert!(
                vm.optimizing_tier_policy
                    .retraining_generation(fid)
                    .is_none()
            );
            for tier in [
                crate::tier_policy::CostedTier::Template,
                crate::tier_policy::CostedTier::Optimizing,
            ] {
                assert_eq!(vm.optimizing_tier_policy.compile_attempts(fid, tier), 0);
            }
        }
        for fid in [before_fid, after_fid] {
            assert_eq!(vm.jit_parameter_widening()[&fid], widening_before[&fid]);
            assert_eq!(vm.jit_entry_bail_counts[&fid], fid + 12);
            assert_eq!(vm.jit_optimized_declined_epoch[&fid], Some(fid + 14));
            assert_eq!(vm.object_literal_layouts()[&(fid, 0)], shape);
            assert_eq!(
                vm.probe_global_identifier(fid, 0).ok(),
                Some(Value::boolean(true))
            );
            assert_eq!(
                vm.cached_roots().function_user_props[&fid].get(),
                vm.global_this()
            );
            assert_eq!(
                (
                    vm.cached_roots().function_prototype_slots[&fid].0.get(),
                    vm.cached_roots().function_prototype_slots[&fid].1
                ),
                (Value::undefined(), false)
            );
            assert!(
                vm.optimizing_tier_policy
                    .retraining_generation(fid)
                    .is_some()
            );
            for tier in [
                crate::tier_policy::CostedTier::Template,
                crate::tier_policy::CostedTier::Optimizing,
            ] {
                assert_eq!(vm.optimizing_tier_policy.compile_attempts(fid, tier), 1);
            }
            for (pc, reason) in [(0, ExitReason::ShapeGuard), (7, ExitReason::IdentityGuard)] {
                let key = (fid, pc, reason);
                assert_eq!(
                    vm.jit_optimized_exit_profiles()[&key],
                    profiles_before[&key]
                );
            }
        }
        for pair in &pairs[..2] {
            let head = vm.cached_roots().function_constructor_layouts[&pair.1];
            assert_eq!(
                vm.gc_heap.read_payload(
                    head,
                    crate::constructor_layout::ConstructorLayoutBody::base_function_id
                ),
                pair.0,
                "evicted base keys were pruned without retaining their code"
            );
            assert_eq!(
                vm.gc_heap.read_payload(
                    head,
                    crate::constructor_layout::ConstructorLayoutBody::samples_remaining
                ),
                7
            );
        }
    }
}
