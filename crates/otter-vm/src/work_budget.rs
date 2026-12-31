//! Unified work-slice budget and VM accounting snapshots.
//!
//! This module owns the VM-side data contract for BEAM-style runtime
//! accounting: work units, turn latency, allocation pressure, host-op enqueue
//! counts, and major call-shape counters. Observe mode records them without
//! changing execution; Reject mode turns a crossing into a structural error;
//! Yield rotates slices but rejects cumulative and external memory overruns.
//!
//! # Contents
//! - [`WorkBudget`] — optional isolate and per-slice policy limits and enforcement mode.
//! - [`WorkBudgetExceededAction`] — outcome policy when a limit is crossed.
//! - [`WorkBudgetStats`] — aggregate counters exposed for diagnostics.
//! - [`WorkBudgetTelemetry`] — the shareable cell an embedder reads the
//!   counters from without owning the isolate.
//! - Budget checks consume the static charge baked in canonical wordcode.
//!
//! # Invariants
//! - Budget DTOs are owned, copyable data; no VM handles cross the boundary.
//! - Bytecode, generated backedges, native calls/iterations, GC, RegExp, and
//!   microtasks debit one monotonic work-unit counter.
//! - [`WorkBudgetExceededAction::Observe`] records an exceedance,
//!   [`WorkBudgetExceededAction::Reject`] returns a structural error, and
//!   [`WorkBudgetExceededAction::Yield`] rotates the owning isolate's work
//!   slice without exposing an ECMAScript completion.
//! - Native calls completed in the interpreter retain their full batch weight.
//! - Work accounting is approximate and stable, not a wall-clock timer.
//! - Telemetry is published at slice boundaries and at every enforcement
//!   rejection, so a reader observes whole slices rather than a torn count.
//!
//! # See also
//! - [`crate::Interpreter`]
//! - [`crate::VmError`]

#[cfg(test)]
use otter_bytecode::Op;
#[cfg(test)]
use otter_bytecode::wordcode::work_units as opcode_work_units;
use otter_gc::GcHeap;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Execution policy for an isolate and its individual work slices.
///
/// Interpreter dispatch checks enforcing budgets before every instruction.
/// Native JIT loops decrement an inline fuel counter and re-enter the same
/// checkpoint in bounded batches. Microtasks, native calls/iterations, RegExp,
/// and GC all debit that same work counter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkBudget {
    /// Outcome policy when a configured limit is crossed.
    pub on_exceeded: WorkBudgetExceededAction,
    /// Cumulative work allowance since bootstrap or an explicit statistics reset.
    /// Across yields and separate guest entries this counter keeps advancing.
    /// Reject and Yield both stop at the first checkpoint above the limit.
    /// Observe only counts over-budget slices. Each worker has its own counter.
    pub max_total_work_units: Option<u64>,
    /// Maximum unified work units per contiguous isolate slice.
    pub max_work_units_per_turn: Option<u64>,
    /// Maximum GC-cell allocation bytes per isolate work slice.
    pub max_allocated_bytes_per_turn: Option<u64>,
    /// Maximum host operations enqueued per isolate work slice.
    pub max_host_ops_per_turn: Option<u64>,
    /// Maximum contiguous slice duration in nanoseconds.
    pub max_turn_nanos: Option<u64>,
    /// Maximum outstanding off-slot/external bytes at a checkpoint.
    pub max_external_bytes: Option<u64>,
}

impl WorkBudget {
    #[must_use]
    pub(crate) const fn enforces_on_exceedance(self) -> bool {
        !matches!(self.on_exceeded, WorkBudgetExceededAction::Observe)
    }

    #[must_use]
    pub(crate) fn admits_snapshot_work(self, total: u64) -> bool {
        total <= crate::snapshot::data::MAX_SPENT
            && (!self.enforces_on_exceedance()
                || self.max_total_work_units.is_none_or(|limit| total <= limit))
    }

    #[must_use]
    pub(crate) const fn yields_on_exceedance(self) -> bool {
        matches!(self.on_exceeded, WorkBudgetExceededAction::Yield)
    }

    #[must_use]
    pub(crate) const fn needs_heap_checkpoint(self) -> bool {
        self.max_total_work_units.is_some()
            || self.max_work_units_per_turn.is_some()
            || self.max_allocated_bytes_per_turn.is_some()
            || self.max_external_bytes.is_some()
    }
}

/// Isolate-side admission for the next slice of one managed command.
///
/// The runner calls this with a closed slice and no telemetry lock held.
/// Keep the wait interruptible. Returning false aborts the command.
pub trait WorkSliceGate: Send {
    /// Wait for permission to continue the same turn.
    fn resume(&self, stats: WorkBudgetStats, interrupt: &crate::InterruptFlag) -> bool;
}

/// Result of a cooperative work-budget checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkBudgetCheckpoint {
    Continue,
    Yield,
}

/// What the VM does when an observed budget limit is crossed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkBudgetExceededAction {
    /// Record stats only. This preserves existing JS-visible behavior.
    #[default]
    Observe,
    /// Return a structural budget error at the next VM checkpoint.
    Reject,
    /// Cooperatively rotate the current isolate work slice, then resume the
    /// same ECMAScript turn before any later macrotask. A non-resettable
    /// external-memory or cumulative work overage always rejects.
    Yield,
}

/// Shareable cell carrying one isolate's budget counters off its own thread.
///
/// The interpreter owns the authoritative [`WorkBudgetStats`] and copies
/// them here at each slice boundary and at each enforcement rejection.
/// A holder of the cell — a runtime handle, an embedder, a telemetry
/// exporter — therefore reads whole turns, never a count torn out of the
/// middle of one. Cloning shares the same cell; two isolates never publish
/// into one.
#[derive(Clone, Debug, Default)]
pub struct WorkBudgetTelemetry(Arc<Mutex<WorkBudgetStats>>);

impl WorkBudgetTelemetry {
    /// Create an unpublished cell whose counters are all zero.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Read the counters published by the owning isolate's most recent
    /// boundary.
    #[must_use]
    pub fn snapshot(&self) -> WorkBudgetStats {
        *self.lock()
    }

    pub(crate) fn publish(&self, stats: WorkBudgetStats) {
        *self.lock() = stats;
    }

    /// A publisher that panicked mid-write would leave the cell poisoned;
    /// the counters are plain copyable data, so recovering the value is
    /// sound and keeps telemetry readable after an unrelated panic.
    fn lock(&self) -> std::sync::MutexGuard<'_, WorkBudgetStats> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Aggregate VM resource counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkBudgetStats {
    /// Isolate work slices started.
    pub turns_started: u64,
    /// Isolate work slices completed, yielded, or errored.
    pub turns_finished: u64,
    /// Total unified work units charged.
    pub work_units_executed: u64,
    /// RegExp backtrack points charged into `work_units_executed`.
    pub regex_backtrack_steps: u64,
    /// GC work units charged into `work_units_executed`.
    pub gc_work_units: u64,
    /// GC work charged since the active slice began. Used to make repeated
    /// heap checkpoints idempotent.
    pub current_turn_gc_work_units: u64,
    /// `work_units_executed` sampled when the active work slice began. The
    /// slice-local count is the delta against it ([`Self::current_turn_work_units`]),
    /// so the per-instruction charge updates exactly one counter.
    pub turn_start_work_units: u64,
    /// Largest completed work-slice unit count.
    pub max_turn_work_units: u64,
    /// GC-cell allocation bytes observed in the active slice.
    pub current_turn_allocated_bytes: u64,
    /// Largest completed slice GC-cell allocation byte count.
    pub max_turn_allocated_bytes: u64,
    /// Longest completed work-slice duration in nanoseconds.
    pub max_turn_nanos: u64,
    /// Times an observed work slice exceeded a configured limit.
    pub budget_limit_observations: u64,
    /// Bytecode call frames entered.
    pub bytecode_calls: u64,
    /// Native calls invoked through the VM call glue.
    pub native_calls: u64,
    /// Constructor calls entered through `new` or synchronous construct.
    pub construct_calls: u64,
    /// Host operations enqueued from VM execution.
    pub host_ops_enqueued: u64,
    /// Host operations enqueued in the currently active root turn.
    pub current_turn_host_ops: u64,
    /// Largest completed work-slice host-op enqueue count.
    pub max_turn_host_ops: u64,
    /// Microtask drain calls entered.
    pub microtask_drains: u64,
    /// Microtasks executed by drain loops.
    pub microtasks_executed: u64,
    /// Object allocations observed across VM work slices.
    pub allocated_objects_observed: u64,
    /// GC-cell allocation bytes observed across VM work slices.
    pub allocated_bytes_observed: u64,
    /// Largest live heap byte count observed at a work-slice boundary.
    pub max_live_heap_bytes: u64,
    /// Largest tracked heap byte count observed at a work-slice boundary.
    pub max_tracked_heap_bytes: u64,
    /// Largest outstanding off-slot/external byte count observed at a
    /// work-slice boundary.
    pub max_external_bytes_observed: u64,
    /// Outstanding off-slot/external bytes observed at the latest work-slice
    /// boundary.
    pub current_external_bytes: u64,
    /// Deepest stack length observed at an instruction checkpoint.
    pub max_stack_depth_observed: u32,
    /// Cooperative yields caused by budget enforcement.
    pub forced_yields: u64,
    /// Yields after reconstructing loops entered through optimized function
    /// calls. Outer callers can still own native frames.
    pub optimized_entry_yields: u64,
    /// Yields after reconstructing loops entered through optimized OSR.
    pub optimized_osr_yields: u64,
    /// Subset of optimized entry and OSR yields that restored inline descendants.
    pub optimized_inline_yields: u64,
    /// Hard budget rejections caused by budget enforcement.
    pub budget_rejections: u64,
}

impl WorkBudgetStats {
    /// Work units charged since the active isolate slice began.
    #[must_use]
    pub const fn current_turn_work_units(&self) -> u64 {
        self.work_units_executed
            .saturating_sub(self.turn_start_work_units)
    }

    pub(crate) fn begin_turn(&mut self) {
        self.turns_started = self.turns_started.saturating_add(1);
        self.turn_start_work_units = self.work_units_executed;
        self.current_turn_allocated_bytes = 0;
        self.current_turn_host_ops = 0;
        self.current_external_bytes = 0;
        self.current_turn_gc_work_units = 0;
    }

    pub(crate) fn finish_turn(&mut self, elapsed: Duration, budget: WorkBudget) {
        self.turns_finished = self.turns_finished.saturating_add(1);
        let turn_work_units = self.current_turn_work_units();
        self.max_turn_work_units = self.max_turn_work_units.max(turn_work_units);
        self.max_turn_allocated_bytes = self
            .max_turn_allocated_bytes
            .max(self.current_turn_allocated_bytes);
        self.max_turn_host_ops = self.max_turn_host_ops.max(self.current_turn_host_ops);
        let nanos = duration_nanos(elapsed);
        self.max_turn_nanos = self.max_turn_nanos.max(nanos);
        if self.limit_exceeded(nanos, budget).is_some() {
            self.budget_limit_observations = self.budget_limit_observations.saturating_add(1);
        }
        self.turn_start_work_units = self.work_units_executed;
        self.current_turn_allocated_bytes = 0;
        self.current_turn_host_ops = 0;
        self.current_external_bytes = 0;
        self.current_turn_gc_work_units = 0;
    }

    pub(crate) fn record_turn_heap_delta(
        &mut self,
        start: RuntimeHeapSnapshot,
        end: RuntimeHeapSnapshot,
    ) {
        self.observe_current_turn_heap_delta(start, end);
        self.allocated_objects_observed = self.allocated_objects_observed.saturating_add(
            end.allocated_objects_total
                .saturating_sub(start.allocated_objects_total),
        );
        self.allocated_bytes_observed = self
            .allocated_bytes_observed
            .saturating_add(self.current_turn_allocated_bytes);
    }

    pub(crate) fn observe_current_turn_heap_delta(
        &mut self,
        start: RuntimeHeapSnapshot,
        end: RuntimeHeapSnapshot,
    ) {
        let turn_gc_work = end.gc_work_total.saturating_sub(start.gc_work_total);
        let additional_gc_work = turn_gc_work.saturating_sub(self.current_turn_gc_work_units);
        self.current_turn_gc_work_units = turn_gc_work;
        self.record_gc_work(additional_gc_work);
        self.current_turn_allocated_bytes = end
            .allocated_bytes_total
            .saturating_sub(start.allocated_bytes_total);
        self.max_live_heap_bytes = self.max_live_heap_bytes.max(end.live_bytes);
        self.max_tracked_heap_bytes = self.max_tracked_heap_bytes.max(end.tracked_heap_bytes);
        self.max_external_bytes_observed = self
            .max_external_bytes_observed
            .max(end.external_reserved_bytes);
        self.current_external_bytes = end.external_reserved_bytes;
    }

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

    pub(crate) fn record_native_call(&mut self) {
        self.record_native_calls(1);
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

/// Heap snapshot used for turn-boundary allocation deltas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RuntimeHeapSnapshot {
    allocated_objects_total: u64,
    allocated_bytes_total: u64,
    live_bytes: u64,
    tracked_heap_bytes: u64,
    external_reserved_bytes: u64,
    gc_work_total: u64,
}

impl RuntimeHeapSnapshot {
    pub(crate) fn from_heap(heap: &mut GcHeap) -> Self {
        // Counters only: a checkpoint runs every turn and must not complete
        // a lazy sweep the way a full statistics read does.
        let (tracked_heap_bytes, external_reserved_bytes) = heap.byte_counters();
        let (allocated_objects_total, allocated_bytes_total, live_bytes) =
            heap.allocation_counters();
        let (gc_cycles, minor_gc_cycles, minor_slots_scanned) = heap.collection_counters();
        Self {
            allocated_objects_total,
            allocated_bytes_total,
            live_bytes: u64::try_from(live_bytes).unwrap_or(u64::MAX),
            tracked_heap_bytes,
            external_reserved_bytes,
            // Full collections have no cumulative visited-slot counter yet;
            // give each cycle a fixed base cost. Minor collections expose the
            // exact slot walk, plus a fixed cycle cost for root processing.
            gc_work_total: gc_cycles
                .saturating_mul(1_024)
                .saturating_add(minor_gc_cycles.saturating_mul(64))
                .saturating_add(minor_slots_scanned),
        }
    }
}

fn duration_nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Only slice-local limits can be resolved by starting a new slice.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkLimit {
    Slice,
    ExternalMemory,
    TotalWork,
}

impl WorkBudgetStats {
    /// Remaining cumulative allowance at this reading, or None if unbounded.
    #[must_use]
    pub fn remaining_work_units(&self, budget: WorkBudget) -> Option<u64> {
        budget
            .max_total_work_units
            .map(|limit| limit.saturating_sub(self.work_units_executed))
    }

    pub(crate) fn limit_exceeded(&self, nanos: u64, budget: WorkBudget) -> Option<WorkLimit> {
        if budget
            .max_total_work_units
            .is_some_and(|limit| self.work_units_executed > limit)
        {
            return Some(WorkLimit::TotalWork);
        }
        if budget
            .max_external_bytes
            .is_some_and(|limit| self.current_external_bytes > limit)
        {
            return Some(WorkLimit::ExternalMemory);
        }
        let exceeded = budget
            .max_work_units_per_turn
            .is_some_and(|limit| self.current_turn_work_units() > limit)
            || budget
                .max_allocated_bytes_per_turn
                .is_some_and(|limit| self.current_turn_allocated_bytes > limit)
            || budget
                .max_host_ops_per_turn
                .is_some_and(|limit| self.current_turn_host_ops > limit)
            || budget.max_turn_nanos.is_some_and(|limit| nanos > limit);
        exceeded.then_some(WorkLimit::Slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_opcodes_charge_more_than_register_ops() {
        assert!(opcode_work_units(Op::Call) > opcode_work_units(Op::LoadUndefined));
        assert!(opcode_work_units(Op::Eval) > opcode_work_units(Op::Call));
    }

    #[test]
    fn every_opcode_has_a_nonzero_static_work_charge() {
        for schema in otter_bytecode::opcode_schema::OPCODE_SCHEMA {
            let op = schema.op;
            assert_ne!(opcode_work_units(op), 0, "missing work charge for {op:?}");
        }
    }

    #[test]
    fn total_is_inclusive_and_a_double_crossing_counts_once() {
        let budget = WorkBudget {
            max_total_work_units: Some(10),
            max_work_units_per_turn: Some(5),
            ..WorkBudget::default()
        };
        let mut stats = WorkBudgetStats::default();
        for _ in 0..2 {
            stats.begin_turn();
            stats.record_work(5);
            stats.finish_turn(Duration::ZERO, budget);
        }
        assert_eq!(stats.remaining_work_units(budget), Some(0));
        assert_eq!(stats.budget_limit_observations, 0);
        stats.begin_turn();
        stats.record_work(6);
        assert!(matches!(
            stats.limit_exceeded(0, budget),
            Some(WorkLimit::TotalWork)
        ));
        stats.finish_turn(Duration::ZERO, budget);
        assert_eq!(stats.budget_limit_observations, 1);
    }

    #[test]
    fn observe_mode_records_exceedance_without_rejection() {
        let budget = WorkBudget {
            on_exceeded: WorkBudgetExceededAction::Observe,
            max_work_units_per_turn: Some(1),
            max_allocated_bytes_per_turn: None,
            max_host_ops_per_turn: None,
            max_turn_nanos: None,
            max_external_bytes: None,
            max_total_work_units: None,
        };
        let mut stats = WorkBudgetStats::default();
        stats.begin_turn();
        stats.record_work(2);
        stats.finish_turn(Duration::from_nanos(0), budget);
        assert_eq!(stats.budget_limit_observations, 1);
        assert_eq!(stats.turns_finished, 1);
    }
}
