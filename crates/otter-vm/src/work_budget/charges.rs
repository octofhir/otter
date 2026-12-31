//! Work weights and operation boundaries shared by VM execution paths.
//!
//! # Contents
//! - [WorkBudgetStats] accumulates weighted operations and diagnostic totals.
//! - [Interpreter] checks budgets at native calls, batches and matcher exits.
//!
//! # Invariants
//! Charge a batch once. Native loops poll cancellation before performing
//! guest effects. A completed matcher reports its work before exposing a result.
//! Synchronous operations may report the first unit past a rejecting limit.
//!
//! # See also
//! [super::slice] controls suspension, enforcement and telemetry publication.

#![forbid(unsafe_code)]

use super::WorkBudgetStats;
use crate::{Interpreter, VmError};

impl WorkBudgetStats {
    /// Meter one operation's work weight. Wrapping rather than
    /// saturating: this runs on every dispatched instruction, and exhausting a
    /// `u64` work count is unreachable, so the saturation test is pure hot
    /// path cost.
    #[inline]
    pub(crate) fn record_work(&mut self, units: u64) {
        self.work_units_executed = self.work_units_executed.wrapping_add(units);
    }

    /// Charge exact matcher work both to its diagnostic counter and to the
    /// shared work ledger used by the isolate work budget.
    pub(crate) fn record_regex_backtrack_steps(&mut self, steps: u64) {
        self.regex_backtrack_steps = self.regex_backtrack_steps.saturating_add(steps);
        self.record_work(steps);
    }

    pub(crate) fn record_bytecode_calls(&mut self, calls: u64) {
        self.bytecode_calls = self.bytecode_calls.saturating_add(calls);
    }

    pub(crate) fn record_native_calls(&mut self, count: u64) {
        self.native_calls = self.native_calls.saturating_add(count);
        self.record_work(count.wrapping_mul(8));
    }

    pub(crate) fn record_construct_call(&mut self) {
        self.construct_calls = self.construct_calls.saturating_add(1);
        self.record_work(8);
    }

    pub(crate) fn record_host_op_enqueued(&mut self) {
        self.host_ops_enqueued = self.host_ops_enqueued.saturating_add(1);
        self.current_turn_host_ops = self.current_turn_host_ops.saturating_add(1);
    }

    pub(crate) fn record_microtask_drain_started(&mut self) {
        self.microtask_drains = self.microtask_drains.saturating_add(1);
    }

    pub(crate) fn record_microtask_executed(&mut self) {
        self.microtasks_executed = self.microtasks_executed.saturating_add(1);
        self.record_work(8);
    }

    pub(crate) fn record_budget_rejection(&mut self) {
        self.budget_rejections = self.budget_rejections.saturating_add(1);
    }

    pub(crate) fn record_forced_yield(&mut self) {
        self.forced_yields = self.forced_yields.saturating_add(1);
    }

    pub(crate) fn record_gc_work(&mut self, units: u64) {
        self.gc_work_units = self.gc_work_units.saturating_add(units);
        self.record_work(units);
    }
}

impl Interpreter {
    /// Reconcile a cold batch of bytecode call entries without one VM
    /// transition per generated call.
    pub(crate) fn record_runtime_bytecode_calls(&mut self, calls: u64) {
        self.work_budget_stats.record_bytecode_calls(calls);
    }

    pub(crate) fn record_runtime_native_call(&mut self) -> Result<(), VmError> {
        self.work_budget_stats.record_native_calls(1);
        self.enforce_work_budget_checkpoint()
    }

    /// Charge one native iteration before its observable work. A straight-line
    /// compiled or native callback need not encounter a bytecode/backedge poll,
    /// so its owning native loop must remain cancellable on its own.
    #[inline]
    pub(crate) fn charge_native_loop_iteration(&mut self) -> Result<(), VmError> {
        self.charge_native_loop_work(1)
    }

    /// Account for a non-reentrant native batch before its effects. Owners
    /// must bound batches for cancellation and use per-operation checkpoints
    /// when enforcing budgets require a precise committed prefix.
    #[inline]
    pub(crate) fn charge_native_loop_work(&mut self, units: u64) -> Result<(), VmError> {
        if self.interrupt.is_set() {
            return Err(VmError::Interrupted);
        }
        self.work_budget_stats.record_work(units);
        self.enforce_work_budget_checkpoint()
    }

    /// One RegExp search's step limit and the isolate's reusable matcher
    /// buffers.
    pub(crate) fn regex_search(&self) -> crate::regexp::RegexSearch<'_> {
        crate::regexp::RegexSearch::new(self.synchronous_work_limit(), &self.regex_scratch)
    }

    /// A synchronous guest cannot yield inside a batch. Bound it by the
    /// tighter rejecting limit, allowing one step to register the crossing.
    pub(crate) fn synchronous_work_limit(&self) -> u64 {
        let budget = self.work_budget;
        if !budget.enforces_on_exceedance() {
            return u64::MAX;
        }
        let mut remaining = self
            .work_budget_stats
            .remaining_work_units(budget)
            .unwrap_or(u64::MAX);
        if !budget.yields_on_exceedance()
            && let Some(max) = budget.max_work_units_per_turn
        {
            remaining =
                remaining.min(max.saturating_sub(self.work_budget_stats.current_turn_work_units()));
        }
        remaining.saturating_add(1)
    }

    /// Charge one completed RegExp engine attempt to the current root turn.
    /// The matcher itself is synchronous, so this checkpoint runs immediately
    /// after it returns and before any result becomes JavaScript-visible.
    #[inline]
    pub(crate) fn charge_regex_backtrack_steps(&mut self, steps: u64) -> Result<(), VmError> {
        self.work_budget_stats.record_regex_backtrack_steps(steps);
        self.enforce_work_budget_checkpoint()
    }

    pub(crate) fn record_runtime_construct_call(&mut self) -> Result<(), VmError> {
        self.work_budget_stats.record_construct_call();
        self.enforce_work_budget_checkpoint()
    }
}
