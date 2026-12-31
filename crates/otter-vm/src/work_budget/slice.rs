//! One isolate work turn shared by nested guest entries and job drains.
//!
//! # Contents
//! - [WorkTurn] distinguishes an idle isolate, a running slice and a closed
//!   slice waiting for permission to resume.
//! - [WorkSlice] samples the heap and clock according to the active limits.
//! - [Interpreter::with_work_budget_turn] owns entry and final publication.
//!
//! # Invariants
//! Nested entries share the caller's accounting. Closing a slice moves out
//! both baselines together. A cancelled rotation cannot publish it again.
//! No telemetry lock is held during a host wait. A resumed turn starts with
//! fresh heap and time baselines while cumulative work survives.
//!
//! # See also
//! [super::charges] owns operation weights. [super::WorkBudget] owns policy.

#![forbid(unsafe_code)]

use super::{
    WorkBudget, WorkBudgetCheckpoint, WorkBudgetStats, WorkBudgetTelemetry, WorkLimit,
    WorkSliceGate, duration_nanos,
};
use crate::{Interpreter, NativeError, VmError};
use otter_gc::GcHeap;
use std::time::Instant;

#[derive(Default)]
pub(crate) enum WorkTurn {
    #[default]
    Idle,
    Running(WorkSlice),
    Paused,
}

pub(crate) struct WorkSlice {
    started: Instant,
    heap: HeapSample,
    clock_due: u64,
    elapsed_nanos: u64,
}

impl WorkSlice {
    fn start(stats: &mut WorkBudgetStats, heap: &GcHeap) -> Self {
        stats.begin_turn();
        Self {
            started: Instant::now(),
            heap: HeapSample::from_heap(heap),
            clock_due: 0,
            elapsed_nanos: 0,
        }
    }

    fn check(
        &mut self,
        stats: &mut WorkBudgetStats,
        heap: &GcHeap,
        budget: WorkBudget,
    ) -> Option<WorkLimit> {
        if budget.needs_heap_checkpoint() {
            stats.observe_current_turn_heap_delta(self.heap, HeapSample::from_heap(heap));
        }
        // Integer limits stay exact. Only a time limit requires a clock
        // sample inside the slice. Final telemetry always uses elapsed time.
        if budget.max_turn_nanos.is_some() {
            const CLOCK_INTERVAL: u64 = 1024;
            let units = stats.current_turn_work_units();
            if units >= self.clock_due {
                self.clock_due = units.saturating_add(CLOCK_INTERVAL);
                self.elapsed_nanos = duration_nanos(self.started.elapsed());
            }
        }
        stats.limit_exceeded(self.elapsed_nanos, budget)
    }

    fn close(self, vm: &mut Interpreter) {
        vm.work_budget_stats
            .record_turn_heap_delta(self.heap, HeapSample::from_heap(&vm.gc_heap));
        vm.work_budget_stats
            .finish_turn(self.started.elapsed(), vm.work_budget);
        vm.publish_work_budget_telemetry();
    }
}

impl Interpreter {
    /// Return the current per-slice work budget policy.
    #[must_use]
    pub fn work_budget(&self) -> WorkBudget {
        self.work_budget
    }

    /// Set the per-slice work budget policy.
    ///
    /// Observe records crossings, Reject returns [`VmError::BudgetExceeded`],
    /// and Yield rotates the owning isolate's slice before resuming the same
    /// ECMAScript turn.
    pub fn set_work_budget(&mut self, budget: WorkBudget) {
        self.work_budget = budget;
    }

    /// Return aggregate work-budget/resource counters.
    #[must_use]
    pub fn work_budget_stats(&self) -> WorkBudgetStats {
        self.work_budget_stats
    }

    /// Return the shareable cell this isolate publishes its budget counters
    /// to.
    #[must_use]
    pub fn work_budget_telemetry(&self) -> WorkBudgetTelemetry {
        self.work_budget_telemetry.clone()
    }

    /// Publish this isolate's budget counters into `telemetry` from now on.
    ///
    /// The runtime installs one cell per isolate before the first turn, so a
    /// worker never publishes into its parent's counters.
    pub fn set_work_budget_telemetry(&mut self, telemetry: WorkBudgetTelemetry) {
        self.work_budget_telemetry = telemetry;
        self.publish_work_budget_telemetry();
    }

    pub(crate) fn publish_work_budget_telemetry(&self) {
        self.work_budget_telemetry.publish(self.work_budget_stats);
    }

    /// Import closed-slice work without manufacturing a turn or resetting
    /// charges incurred by the receiving runtime during initialization.
    pub(crate) fn inherit_snapshot_work(&mut self, spent: u64) -> Result<(), NativeError> {
        let total = self
            .work_budget_stats
            .work_units_executed
            .checked_add(spent);
        let Some(total) = total.filter(|&n| {
            matches!(self.work_turn, WorkTurn::Idle) && self.work_budget.admits_snapshot_work(n)
        }) else {
            return Err(NativeError::TypeError {
                name: "global snapshot",
                reason: "cannot import work into active or exhausted budget".into(),
            });
        };
        self.work_budget_stats.work_units_executed = total;
        self.work_budget_stats.turn_start_work_units = total;
        self.publish_work_budget_telemetry();
        Ok(())
    }

    /// Reset aggregate counters and restart the cumulative work allowance.
    pub fn reset_work_budget_stats(&mut self) {
        self.work_budget_stats = WorkBudgetStats::default();
        self.work_turn = WorkTurn::Idle;
        self.publish_work_budget_telemetry();
    }

    /// Only the outer entry starts and closes the turn. A yield can replace
    /// the slice while the same synchronous stack remains active.
    pub(crate) fn with_work_budget_turn<R>(&mut self, body: impl FnOnce(&mut Self) -> R) -> R {
        if !matches!(self.work_turn, WorkTurn::Idle) {
            return body(self);
        }
        self.start_work_slice();
        let outcome = body(self);
        if let WorkTurn::Running(slice) = std::mem::take(&mut self.work_turn) {
            slice.close(self);
        }
        outcome
    }

    fn start_work_slice(&mut self) {
        self.work_turn =
            WorkTurn::Running(WorkSlice::start(&mut self.work_budget_stats, &self.gc_heap));
    }

    /// Set the dedicated runner's admission gate for the active command.
    pub fn set_work_slice_gate(&mut self, gate: Option<Box<dyn WorkSliceGate>>) {
        self.work_slice_gate = gate;
    }

    pub(crate) fn rotate_work_budget_slice(&mut self) -> Result<(), VmError> {
        let slice = match std::mem::replace(&mut self.work_turn, WorkTurn::Paused) {
            WorkTurn::Running(slice) => slice,
            inactive => {
                self.work_turn = inactive;
                return Ok(());
            }
        };
        self.work_budget_stats.record_forced_yield();
        slice.close(self);

        // No guest work or telemetry lock spans the wait. The same stack
        // remains live and no later macrotask may overtake this one.
        if let Some(gate) = &self.work_slice_gate {
            if self.interrupt.is_set()
                || !gate.resume(self.work_budget_stats, &self.interrupt)
                || self.interrupt.is_set()
            {
                return Err(VmError::Interrupted);
            }
        } else {
            std::thread::yield_now();
        }

        self.start_work_slice();
        Ok(())
    }

    /// Compiled backedges may have to reconstruct a frame before rotating.
    pub(crate) fn poll_work_budget_checkpoint(&mut self) -> Result<WorkBudgetCheckpoint, VmError> {
        if self.work_budget.enforces_on_exceedance() {
            self.poll_enforced_slice()
        } else {
            Ok(WorkBudgetCheckpoint::Continue)
        }
    }

    fn poll_enforced_slice(&mut self) -> Result<WorkBudgetCheckpoint, VmError> {
        let WorkTurn::Running(slice) = &mut self.work_turn else {
            return Ok(WorkBudgetCheckpoint::Continue);
        };
        let Some(limit) = slice.check(&mut self.work_budget_stats, &self.gc_heap, self.work_budget)
        else {
            return Ok(WorkBudgetCheckpoint::Continue);
        };
        // A reentrant host call may have relaxed the policy since dispatch
        // selected this run. Consult the live action only at a crossing.
        if !self.work_budget.enforces_on_exceedance() {
            return Ok(WorkBudgetCheckpoint::Continue);
        }
        if limit == WorkLimit::Slice && self.work_budget.yields_on_exceedance() {
            return Ok(if crate::local_execution::defer_yield() {
                WorkBudgetCheckpoint::Continue
            } else {
                WorkBudgetCheckpoint::Yield
            });
        }
        self.work_budget_stats.record_budget_rejection();
        self.publish_work_budget_telemetry();
        let message = match limit {
            WorkLimit::TotalWork => "cumulative work budget exceeded",
            _ => "work budget exceeded",
        };
        Err(self.err_budget(message.to_string().into()))
    }

    /// Dispatch already selected the enforcing policy for this run.
    pub(crate) fn check_enforced_slice(&mut self) -> Result<(), VmError> {
        if self.poll_enforced_slice()? == WorkBudgetCheckpoint::Yield {
            self.rotate_work_budget_slice()?;
        }
        Ok(())
    }

    pub(crate) fn enforce_work_budget_checkpoint(&mut self) -> Result<(), VmError> {
        if self.work_budget.enforces_on_exceedance() {
            self.check_enforced_slice()?;
        }
        Ok(())
    }
}

impl WorkBudgetStats {
    fn record_turn_heap_delta(&mut self, start: HeapSample, end: HeapSample) {
        self.observe_current_turn_heap_delta(start, end);
        self.allocated_objects_observed = self.allocated_objects_observed.saturating_add(
            end.allocated_objects_total
                .saturating_sub(start.allocated_objects_total),
        );
        self.allocated_bytes_observed = self
            .allocated_bytes_observed
            .saturating_add(self.current_turn_allocated_bytes);
    }

    fn observe_current_turn_heap_delta(&mut self, start: HeapSample, end: HeapSample) {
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
}

/// Heap snapshot used for turn-boundary allocation deltas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HeapSample {
    allocated_objects_total: u64,
    allocated_bytes_total: u64,
    live_bytes: u64,
    tracked_heap_bytes: u64,
    external_reserved_bytes: u64,
    gc_work_total: u64,
}

impl HeapSample {
    fn from_heap(heap: &GcHeap) -> Self {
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
