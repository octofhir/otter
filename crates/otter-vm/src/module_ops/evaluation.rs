//! Evaluate linked modules and resume parents waiting on top-level await.
//!
//! # Contents
//! - Component discovery, deferred readiness and initializer execution.
//! - Async evaluation order, gate settlement and rejection propagation.
//!
//! # Invariants
//! - The first published record owns the requests, code, metadata and
//!   continuation of its body, even when reached from a different graph.
//! - A deferred read checks every static edge before running any prologue.
//! - The DFS path owns unfinished request cursors. The component stack
//!   retains members until their root closes, even after their cursor ends.
//! - Both stacks contain only URLs and traversal state. JS may collect
//!   or grow the realm registry between two edges.
//! - Initializers re-enter above the current activation floor. Reload the
//!   environment and pending metadata after any collecting closure allocation.
//!   Only the prologue receives metadata. Its context owns the object afterwards.
//! - One settled dependency releases one count. A ready parent can still
//!   reject its ancestors until its own body succeeds.
//! - Reaction closures capture URLs. All moving values stay in records or
//!   scoped handles across allocations.
//!
//! # See also
//! [crate::module_records] and [super] for dynamic import settlement.

#![forbid(unsafe_code)]

use crate::activation_stack::ActivationStack;
use crate::module_records::{ModuleRecordState, ModuleStatus};
use crate::native_abi::CommittedValueError;
use crate::{ExecutionContext, Interpreter, Value, VmError};
use smallvec::SmallVec;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EvaluationMode {
    AllowAsync,
    DeferredRead,
}

/// Remains live until the root of this component closes.
struct ActiveModule {
    url: Arc<str>,
    ancestor: usize,
}

/// Only unfinished visits need a cursor. A module can finish its body
/// while its component is still open.
struct Visit {
    index: usize,
    dependencies: indexmap::set::IntoIter<Arc<str>>,
    pending: usize,
    has_tla: bool,
}

impl Interpreter {
    /// A member can finish while the component root is still parked.
    /// Require the same readiness at the entry and at every static edge.
    fn evaluation_entry(
        &self,
        url: &str,
        mode: EvaluationMode,
    ) -> Result<(&Arc<str>, &ModuleRecordState), VmError> {
        let mut entry = self.module_entry(url).ok_or(VmError::InvalidOperand)?;
        if let Some(root) = &entry.1.cycle_root {
            entry = self.module_entry(root).ok_or(VmError::InvalidOperand)?;
        }
        let (_, record) = entry;
        if mode == EvaluationMode::DeferredRead
            && record.status != ModuleStatus::Evaluated
            && (record.status != ModuleStatus::New || record.has_tla)
        {
            return Err(
                self.err_type("Deferred module is not ready for synchronous evaluation".into())
            );
        }
        Ok(entry)
    }

    /// §16.2.1.4 Evaluate over interpreter-owned records.
    ///
    /// - `Ok(None)` — evaluated synchronously, done.
    /// - `Ok(Some(p))` — evaluating async; `p` settles when the
    ///   module's async subtree settles (or is already settled for an
    ///   `Evaluated` module that went through async evaluation).
    ///
    /// A module that already evaluated async resolves through its
    /// `[[CycleRoot]]`, so waiting on any cycle member waits on the
    /// whole cycle's settlement.
    ///
    /// The first published initializer owns the graph across all callers.
    pub(super) fn evaluate_module(
        &mut self,
        stack: &mut ActivationStack,
        url: &str,
        mode: EvaluationMode,
    ) -> Result<Option<crate::promise::JsPromiseHandle>, VmError> {
        let (key, record) = self.evaluation_entry(url, mode)?;
        match record.status {
            ModuleStatus::Evaluated | ModuleStatus::EvaluatingAsync => {
                if let Some(thrown) = record.error() {
                    self.set_pending_uncaught_throw(thrown);
                    return Err(self.err_uncaught(self.render_thrown(&thrown).into()));
                }
                return Ok(record.gate());
            }
            ModuleStatus::Evaluating { .. } => return Ok(None),
            ModuleStatus::New => {}
        }
        let url_arc = key.clone();
        // §16.2.1.7 InitializeEnvironment — instantiate hoisted
        // function declarations for every module in the subtree
        // before ANY body evaluates, so cyclic importers observe the
        // exporting module's functions during their own evaluation.
        for module in self.modules_to_hoist(key, record, mode)? {
            self.run_module_initializer(stack, &module)?;
        }
        let mut active = Vec::new();
        self.module_evaluation_depth += 1;
        let evaluation = self.inner_module_evaluation(stack, &mut active, url_arc);
        self.module_evaluation_depth -= 1;
        evaluation.map_err(|err| self.fail_evaluation_stack(active, err))
    }

    /// §16.2.1.5 InnerModuleEvaluation. A new vertex starts a visit. An
    /// existing one, including a returning child, completes the incoming
    /// edge using the current record after any intervening JS execution.
    fn inner_module_evaluation(
        &mut self,
        stack: &mut ActivationStack,
        active: &mut Vec<ActiveModule>,
        mut next: Arc<str>,
    ) -> Result<Option<crate::promise::JsPromiseHandle>, VmError> {
        let mut path = Vec::<Visit>::new();
        loop {
            let (key, record) = self.evaluation_entry(&next, EvaluationMode::AllowAsync)?;
            let mut visit = if record.status == ModuleStatus::New {
                let index = active.len();
                let visit = Visit {
                    index,
                    dependencies: self.evaluation_dependencies(&next, record)?,
                    pending: 0,
                    has_tla: record.has_tla,
                };
                self.module_record_mut(&next)?.status = ModuleStatus::Evaluating { index };
                active.push(ActiveModule {
                    url: next,
                    ancestor: index,
                });
                visit
            } else if let Some(mut parent) = path.pop() {
                if let Some(thrown) = record.error() {
                    self.set_pending_uncaught_throw(thrown);
                    return Err(self.err_uncaught(self.render_thrown(&thrown).into()));
                }
                if let ModuleStatus::Evaluating { index } = record.status {
                    let child = active
                        .get(index)
                        .filter(|child| child.url == *key)
                        .ok_or(VmError::InvalidOperand)?;
                    let low = active[parent.index].ancestor.min(child.ancestor);
                    active[parent.index].ancestor = low;
                }
                if record.async_order.is_some() {
                    let waited_on = key.clone();
                    self.module_record_mut(&waited_on)?
                        .async_parent_modules
                        .push(active[parent.index].url.clone());
                    parent.pending += 1;
                }
                parent
            } else {
                debug_assert!(active.is_empty());
                return Ok(record.gate());
            };

            if let Some(dep) = visit.dependencies.next() {
                path.push(visit);
                next = dep;
                continue;
            }
            next = active[visit.index].url.clone();
            self.finish_module_visit(stack, active, &next, visit)?;
        }
    }

    fn evaluation_dependencies(
        &self,
        url: &str,
        record: &ModuleRecordState,
    ) -> Result<indexmap::set::IntoIter<Arc<str>>, VmError> {
        // Step 11 — requested modules in source order. An eager
        // request contributes its target; a defer-phase request
        // contributes GatherAsynchronousTransitiveDependencies of its
        // target (import-defer proposal: a top-level-await module
        // cannot be force-evaluated later, so its TLA roots evaluate
        // eagerly, in request position). A dep that parks does NOT
        // block its later siblings: it only bumps this module's
        // pending count and records the parent edge.
        // Freeze the ordered, unique targets before any body can change
        // which async roots a later deferred request would discover.
        let mut deps = indexmap::IndexSet::new();
        let mut seen = None;
        for (target, deferred) in record.static_requests() {
            if deferred {
                // The current vertex is already active for deferred back-edges.
                let seen = seen.get_or_insert_with(|| std::collections::HashSet::from([url]));
                self.gather_async_transitive_deps(target, seen, &mut deps)?;
            } else {
                let (key, _) = self.module_entry(target).ok_or(VmError::InvalidOperand)?;
                deps.insert(key.clone());
            }
        }
        Ok(deps.into_iter())
    }

    /// Allocate the gate before starting a TLA body. A pending module
    /// resumes from its last dependency's fulfillment instead.
    fn finish_module_visit(
        &mut self,
        stack: &mut ActivationStack,
        active: &mut Vec<ActiveModule>,
        url_arc: &Arc<str>,
        visit: Visit,
    ) -> Result<(), VmError> {
        let Visit {
            index,
            pending,
            has_tla,
            ..
        } = visit;
        if pending > 0 || has_tla {
            // Step 12 — [[AsyncEvaluation]] := true, in evaluation
            // order. The per-module gate promise generalises the
            // spec's capability-on-cycle-root.
            let gate = self.pending_promise_on_stack(stack)?;
            let order = self.next_module_async_order;
            self.next_module_async_order += 1;
            {
                let record = self.module_record_mut(url_arc)?;
                record.pending_async_dependencies = pending;
                record.async_order = Some(order);
                record.evaluation_promise =
                    Some(crate::gc_trace::RootCell::new(gate.body_handle()));
            }
        }
        // A module without pending dependencies runs now. A parked parent
        // enters this same body when its last dependency fulfills.
        if pending == 0 {
            self.run_module_initializer(stack, url_arc)?;
        }

        if active[index].ancestor == index {
            for member in active.drain(index..).rev() {
                let record = self.module_record_mut(&member.url)?;
                if member.url != *url_arc {
                    record.cycle_root = Some(url_arc.clone());
                }
                record.status = if record.async_order.is_some() {
                    ModuleStatus::EvaluatingAsync
                } else {
                    ModuleStatus::Evaluated
                };
            }
        }
        Ok(())
    }

    /// §16.2.1.4 Evaluate step 7 — an abrupt inner completion marks
    /// every module still on the DFS stack `Evaluated` with the thrown
    /// value cached as its `[[EvaluationError]]`.
    fn fail_evaluation_stack(&mut self, active: Vec<ActiveModule>, err: VmError) -> VmError {
        if matches!(err, VmError::Uncaught)
            && let Some(thrown) = self.take_pending_uncaught_throw()
        {
            for member in active {
                self.settle_module(&member.url, Err(thrown));
            }
            self.set_pending_uncaught_throw(thrown);
            return self.err_uncaught((self.render_thrown(&thrown)).into());
        }
        // Infrastructure failure — reset so a later attempt can retry.
        for member in active {
            let Ok(record) = self.module_record_mut(&member.url) else {
                continue;
            };
            record.status = ModuleStatus::New;
            record.pending_async_dependencies = 0;
            record.async_order = None;
            record.evaluation_promise = None;
        }
        err
    }

    /// Import-defer proposal GatherAsynchronousTransitiveDependencies:
    /// collect the not-yet-evaluated top-level-await roots reachable
    /// from a defer-phase request's target. These evaluate eagerly in
    /// the importer's request position; everything else under the
    /// deferred target stays lazy until first namespace access.
    fn gather_async_transitive_deps<'a>(
        &'a self,
        target: &'a str,
        seen: &mut std::collections::HashSet<&'a str>,
        result: &mut indexmap::IndexSet<Arc<str>>,
    ) -> Result<(), VmError> {
        let mut pending: SmallVec<[&str; 8]> = smallvec::smallvec![target];
        while let Some(target) = pending.pop() {
            if !seen.insert(target) {
                continue;
            }
            let (key, record) = self.module_entry(target).ok_or(VmError::InvalidOperand)?;
            match record.status {
                ModuleStatus::Evaluating { .. } => continue,
                ModuleStatus::Evaluated => {
                    // A completed member can still belong to a parked component.
                    if let Some(root) = &record.cycle_root
                        && self
                            .module_record(root)
                            .is_some_and(|r| r.status == ModuleStatus::EvaluatingAsync)
                    {
                        result.insert(root.clone());
                    }
                    continue;
                }
                ModuleStatus::EvaluatingAsync | ModuleStatus::New => {}
            }
            if record.has_tla {
                result.insert(key.clone());
            } else {
                // LIFO discovery must preserve the source order of TLA roots.
                pending.extend(record.static_requests().rev().map(|(url, _)| url));
            }
        }
        Ok(())
    }

    /// Discover unhoisted initializers and check ReadyForSyncExecution in
    /// the same walk. A deferred read must check every static edge, including
    /// defer-phase edges, before running even the first prologue. Borrow keys
    /// during discovery and retain only the work that crosses a GC boundary.
    fn modules_to_hoist<'a>(
        &'a self,
        root: &'a Arc<str>,
        record: &'a ModuleRecordState,
        mode: EvaluationMode,
    ) -> Result<Vec<Arc<str>>, VmError> {
        let mut work = Vec::new();
        let mut stack = vec![(root, record)];
        let mut seen = std::collections::HashSet::from([root.as_ref()]);
        while let Some((key, record)) = stack.pop() {
            if record.source.as_ref().is_some_and(|source| !source.hoisted) {
                work.push(key.clone());
            }
            for (target, _) in record.static_requests() {
                if !seen.insert(target) {
                    continue;
                }
                let (key, child) = self.evaluation_entry(target, mode)?;
                if child.status == ModuleStatus::New {
                    stack.push((key, child));
                }
            }
        }
        Ok(work)
    }

    /// A new record only runs the prologue. Active records enter the same
    /// closure for the body once their last dependency is ready.
    fn run_module_initializer(
        &mut self,
        stack: &mut ActivationStack,
        url: &Arc<str>,
    ) -> Result<(), VmError> {
        let record = self.module_record(url).ok_or(VmError::InvalidOperand)?;
        let hoist_phase = match record.status {
            ModuleStatus::New => true,
            ModuleStatus::Evaluating { .. } | ModuleStatus::EvaluatingAsync => false,
            // An earlier body in the sorted batch may have rejected this parent.
            ModuleStatus::Evaluated => return Ok(()),
        };
        debug_assert_eq!(record.pending_async_dependencies, 0);
        let gated = record.async_order.is_some();
        let source = record.source.as_ref().ok_or(VmError::InvalidOperand)?;
        let context = source.context.clone();
        let function = context
            .exec_function(source.function_id)
            .ok_or(VmError::InvalidOperand)?;
        let initialized = source.init_closure.as_ref().map(|closure| {
            (
                closure.get(),
                record.environment.get(),
                source
                    .pending_meta
                    .as_ref()
                    .map(crate::gc_trace::RootCell::get),
            )
        });
        self.enter_sync_reentry()?;
        let result: Result<_, VmError> = (|| {
            let (self_value, env, meta) = if let Some(values) = initialized {
                values
            } else {
                let closure = self.alloc_module_init_closure(&context, function)?;
                // Closure allocation may have moved both objects.
                let record = self.module_record_mut(url)?;
                let source = record.source.as_mut().ok_or(VmError::InvalidOperand)?;
                source.init_closure = Some(crate::gc_trace::RootCell::new(closure));
                (
                    closure,
                    record.environment.get(),
                    source
                        .pending_meta
                        .as_ref()
                        .map(crate::gc_trace::RootCell::get),
                )
            };
            let mut frame =
                crate::PreparedCall::for_code_block(function, None, self_value, Value::undefined());
            let mut args: SmallVec<[Value; 8]> =
                smallvec::smallvec![Value::object(env), Value::boolean(hoist_phase)];
            if let Some(meta) = meta {
                args.push(Value::object(meta));
            }
            self.bind_bytecode_call_arguments(function, &mut frame, args)?;
            let value = self.run_nested_entry(&context, stack, frame)?;
            if hoist_phase {
                let source = self
                    .module_record_mut(url)?
                    .source
                    .as_mut()
                    .ok_or(VmError::InvalidOperand)?;
                source.hoisted = true;
                source.pending_meta = None;
            }
            if function.is_async {
                Ok(Some(value.as_promise().ok_or(VmError::InvalidOperand)?))
            } else {
                Ok(None)
            }
        })();
        self.leave_sync_reentry();
        if !gated {
            return result.map(|_| ());
        }
        let result = match result {
            Ok(Some(init)) => {
                self.attach_async_module_reactions(stack, &context, url.clone(), init)
            }
            Ok(None) => {
                self.settle_module(url, Ok(()));
                return Ok(());
            }
            Err(err) => Err(err),
        };
        if let Err(err) = result {
            if err.is_fatal() || matches!(err, VmError::OutOfMemory { .. }) {
                return Err(err);
            }
            let reason =
                self.vm_error_to_throwable_with_stack_roots(Some(&context), stack, &err)?;
            self.async_module_execution_rejected(url, reason);
        }
        Ok(())
    }

    /// Attach §16.2.1.9 step 8 reactions to a top-level-await init's
    /// result promise. All walk state lives in the records map — the
    /// closures capture only the module URL.
    fn attach_async_module_reactions(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        url_arc: Arc<str>,
        init: crate::promise::JsPromiseHandle,
    ) -> Result<(), VmError> {
        self.with_handle_scope(|this, scope| {
            let init = this.scoped_value(scope, Value::promise(init));
            let fulfilled_url = url_arc.clone();
            let on_fulfilled = crate::native_function::native_value_with_captures(
                &mut this.gc_heap,
                "AsyncModuleExecutionFulfilled",
                SmallVec::new(),
                move |ncx, _args, _captures| {
                    ncx.with_turn_parts(|interp, stack| {
                        interp
                            .async_module_execution_fulfilled(stack, &fulfilled_url)
                            .map_err(|error| {
                                crate::native_function::vm_to_native_error(
                                    interp,
                                    error,
                                    "AsyncModuleExecutionFulfilled",
                                )
                            })
                    })?;
                    Ok(Value::undefined())
                },
            )
            .map_err(VmError::from)?;
            let fulfilled = this.scoped_value(scope, on_fulfilled);
            let rejected_url = url_arc;
            let on_rejected = crate::native_function::native_value_with_captures(
                &mut this.gc_heap,
                "AsyncModuleExecutionRejected",
                SmallVec::new(),
                move |ncx, args, _captures| {
                    let reason = args.argument(0);
                    ncx.interp_mut()
                        .async_module_execution_rejected(&rejected_url, reason);
                    Ok(Value::undefined())
                },
            )
            .map_err(VmError::from)?;
            let rejected = this.scoped_value(scope, on_rejected);
            // Reload every local after the final capability allocation.
            let capability = crate::PromiseCapability::bare(this.pending_promise_on_stack(stack)?);
            let gate = this
                .escape_scoped(init)
                .as_promise()
                .ok_or(VmError::InvalidOperand)?;
            this.register_promise_reactions(
                gate,
                Some(this.escape_scoped(fulfilled)),
                Some(this.escape_scoped(rejected)),
                capability,
                Some(context.clone()),
            )?;
            Ok(())
        })
    }

    /// §16.2.1.9.4 AsyncModuleExecutionFulfilled: settle the module's
    /// gate, gather the full transitive set of ancestors made ready by
    /// this completion (§16.2.1.9.3 GatherAvailableAncestors), then
    /// execute them sorted by `[[AsyncEvaluationOrder]]`. Gathering
    /// first is what gives siblings their true-order: a grandparent
    /// made ready through one child must not run before the other
    /// child.
    fn async_module_execution_fulfilled(
        &mut self,
        stack: &mut ActivationStack,
        url: &str,
    ) -> Result<(), VmError> {
        let mut parents = self.settle_module(url, Ok(()));
        let mut ready = Vec::new();
        // GatherAvailableAncestors runs without JS or GC. The traversal
        // order is immaterial until the ready set is sorted below.
        while let Some(parent) = parents.pop() {
            let Ok(record) = self.module_record_mut(&parent) else {
                continue;
            };
            if record.status != ModuleStatus::EvaluatingAsync
                || record.pending_async_dependencies == 0
            {
                continue;
            }
            record.pending_async_dependencies -= 1;
            if record.pending_async_dependencies != 0 {
                continue;
            }
            let order = record.async_order.expect("async evaluation has an order");
            ready.push((order, parent));
            if !record.has_tla {
                // Keep these edges on the record for rejection until its body
                // succeeds. TLA parents release their own edges on completion.
                parents.extend(record.async_parent_modules.iter().cloned());
            }
        }
        ready.sort_unstable_by_key(|(order, _)| *order);
        for (_, module) in ready {
            self.run_module_initializer(stack, &module)?;
        }
        Ok(())
    }

    /// Publish the terminal state before enqueuing jobs and transfer each
    /// parent edge exactly once. The record roots a rejection reason.
    fn settle_module(&mut self, url: &str, completion: Result<(), Value>) -> Vec<Arc<str>> {
        let Ok(record) = self.module_record_mut(url) else {
            return Vec::new();
        };
        if record.status == ModuleStatus::Evaluated {
            return Vec::new();
        }
        record.status = ModuleStatus::Evaluated;
        record.async_order = None;
        record.evaluation_error = completion.err().map(crate::gc_trace::RootCell::new);
        let parents = std::mem::take(&mut record.async_parent_modules);
        if let Some(gate) = record.gate() {
            let jobs = match completion {
                Ok(()) => gate.fulfill(&mut self.gc_heap, Value::undefined()),
                Err(reason) => gate.reject(&mut self.gc_heap, reason),
            };
            for job in jobs.jobs {
                self.microtasks_mut().enqueue(job);
            }
        }
        parents
    }

    /// §16.2.1.9.5 Propagate a rejection along unsettled parent edges.
    fn async_module_execution_rejected(&mut self, url: &str, reason: Value) {
        // Rejection queues observable jobs immediately. Preserve depth-first
        // parent order while reusing the first list as an explicit stack.
        let mut parents = self.settle_module(url, Err(reason));
        parents.reverse();
        while let Some(parent) = parents.pop() {
            parents.extend(self.settle_module(&parent, Err(reason)).into_iter().rev());
        }
    }

    /// The record alone owns evaluation state, including a cached abrupt
    /// completion. Never cache a snapshot of exports on the namespace.
    pub(crate) fn evaluate_deferred_namespace(
        &mut self,
        stack: &mut ActivationStack,
        target_url: &str,
    ) -> Result<(), CommittedValueError> {
        self.evaluate_module(stack, target_url, EvaluationMode::DeferredRead)
            .map(|_| ())
            .map_err(CommittedValueError::completed_call)
    }
}
