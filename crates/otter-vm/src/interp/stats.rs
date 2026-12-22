//! Work-budget bookkeeping and JIT runtime counters.
//!
//! # Contents
//! Work-slice begin/finish/checkpoint, bytecode/native/construct
//! call tallies, native iteration checkpoints, JIT stub and fast-path hit
//! counters, microtask drain stats, and property-IC capacity management.
//!
//! # Invariants
//! - Every enforcing checkpoint either continues, rejects, or rotates exactly
//!   one isolate-owned work slice. Cumulative charges survive rotations.
//! - A cooperative yield never exposes a JavaScript completion and never lets
//!   a later macrotask overtake the current turn.
//! - Native iteration checkpoints observe interruption even with an observing
//!   budget and charge actual loop work without inventing native calls.
//!
//! # See also
//! - [`crate::work_budget`] owns the unified counter and enforcement policy.
//! - [`crate::array_prototype`] checkpoints complete generic callback walks.
#![allow(unused_imports)]
use crate::work_budget::{WorkBudgetCheckpoint, WorkLimit};
use crate::*;

/// Turn work units between two clock reads of a work-budget checkpoint.
const WORK_BUDGET_CLOCK_UNITS: u64 = 1024;

enum SliceEnd {
    TurnComplete,
    Yield,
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
        let Some(total) = total
            .filter(|&n| self.work_budget_depth == 0 && self.work_budget.admits_snapshot_work(n))
        else {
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
        self.work_budget_depth = 0;
        self.work_budget_slice_started_at = None;
        self.work_budget_heap_start = None;
        self.publish_work_budget_telemetry();
    }

    pub(crate) fn begin_work_budget_turn(&mut self) {
        if self.work_budget_depth == 0 {
            self.start_work_slice();
        }
        self.work_budget_depth = self.work_budget_depth.saturating_add(1);
    }

    pub(crate) fn finish_work_budget_turn(&mut self) {
        self.work_budget_depth = self.work_budget_depth.saturating_sub(1);
        if self.work_budget_depth == 0 {
            self.finish_work_slice(SliceEnd::TurnComplete);
        }
    }

    // Entering a turn and resuming a suspended turn both start a new slice.
    // Neither the elapsed clock nor allocation deltas span the host wait.
    fn start_work_slice(&mut self) {
        debug_assert!(self.work_budget_slice_started_at.is_none());
        self.work_budget_stats.begin_turn();
        self.work_budget_slice_started_at = Some(std::time::Instant::now());
        self.work_budget_clock_due = 0;
        self.work_budget_elapsed_nanos = 0;
        self.work_budget_heap_start = Some(RuntimeHeapSnapshot::from_heap(&mut self.gc_heap));
    }

    // A cancelled yield already published the final slice. Unwinding its
    // enclosing turn must neither publish it twice nor start another slice.
    fn finish_work_slice(&mut self, reason: SliceEnd) -> bool {
        let Some(started_at) = self.work_budget_slice_started_at.take() else {
            return false;
        };
        if let Some(start_heap) = self.work_budget_heap_start.take() {
            let end_heap = RuntimeHeapSnapshot::from_heap(&mut self.gc_heap);
            self.work_budget_stats
                .record_turn_heap_delta(start_heap, end_heap);
        }
        if matches!(reason, SliceEnd::Yield) {
            self.work_budget_stats.record_forced_yield();
        }
        self.work_budget_stats
            .finish_turn(started_at.elapsed(), self.work_budget);
        self.publish_work_budget_telemetry();
        true
    }

    /// An observing budget never checks: callers on every native call and
    /// RegExp search pay one test, not a call.
    #[inline]
    fn poll_work_budget_checkpoint(&mut self) -> Result<WorkBudgetCheckpoint, VmError> {
        if !self.work_budget.enforces_on_exceedance() {
            return Ok(WorkBudgetCheckpoint::Continue);
        }
        self.poll_enforced_work_budget_checkpoint()
    }

    #[inline(never)]
    fn poll_enforced_work_budget_checkpoint(&mut self) -> Result<WorkBudgetCheckpoint, VmError> {
        let Some(started_at) = self.work_budget_slice_started_at else {
            return Ok(WorkBudgetCheckpoint::Continue);
        };
        if self.work_budget.needs_heap_checkpoint()
            && let Some(start_heap) = self.work_budget_heap_start
        {
            let end_heap = RuntimeHeapSnapshot::from_heap(&mut self.gc_heap);
            self.work_budget_stats
                .observe_current_turn_heap_delta(start_heap, end_heap);
        }
        // The clock is read once per `WORK_BUDGET_CLOCK_UNITS` of work: a
        // native call records eight units and reading time costs as much as
        // the call itself. The integer limits below stay exact.
        let units = self.work_budget_stats.current_turn_work_units();
        if units >= self.work_budget_clock_due {
            self.work_budget_clock_due = units.saturating_add(WORK_BUDGET_CLOCK_UNITS);
            self.work_budget_elapsed_nanos =
                u64::try_from(started_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
        }
        if let Some(limit) = self
            .work_budget_stats
            .limit_exceeded(self.work_budget_elapsed_nanos, self.work_budget)
        {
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
            return Err(self.err_budget(message.to_string().into()));
        }
        Ok(WorkBudgetCheckpoint::Continue)
    }

    /// Set the dedicated runner's admission gate for the active command.
    pub fn set_work_slice_gate(&mut self, gate: Option<Box<dyn work_budget::WorkSliceGate>>) {
        self.work_slice_gate = gate;
    }

    pub(crate) fn rotate_work_budget_slice(&mut self) -> Result<(), VmError> {
        if !self.finish_work_slice(SliceEnd::Yield) {
            return Ok(());
        }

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

    #[inline]
    pub(crate) fn enforce_work_budget_checkpoint(&mut self) -> Result<(), VmError> {
        if self.poll_work_budget_checkpoint()? == WorkBudgetCheckpoint::Yield {
            self.rotate_work_budget_slice()?;
        }
        Ok(())
    }

    pub(crate) fn record_runtime_bytecode_call(&mut self) {
        self.record_runtime_bytecode_calls(1);
    }

    /// Reconcile a cold batch of bytecode call entries without one VM
    /// transition per generated call.
    pub(crate) fn record_runtime_bytecode_calls(&mut self, calls: u64) {
        self.work_budget_stats.record_bytecode_calls(calls);
    }

    pub(crate) fn record_runtime_native_call(&mut self) -> Result<(), VmError> {
        self.work_budget_stats.record_native_call();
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

    pub(crate) fn record_runtime_host_op_enqueued(&mut self) {
        self.work_budget_stats.record_host_op_enqueued();
    }

    /// Poll interrupts and the work budget from compiled loop backedges.
    ///
    /// Baseline code reaches this through a leaf VM-native runtime stub. The
    /// interpreter charges every opcode; compiled code has no per-op VM tick, so
    /// it charges a bounded backedge batch and then reuses the same budget
    /// checkpoint. This keeps timeout/budget semantics independent of whether a
    /// hot loop has OSR'd into native code.
    pub(crate) fn jit_backedge_poll(&mut self) -> Result<WorkBudgetCheckpoint, VmError> {
        self.record_jit_runtime_stub_class(native_abi::STUB_JIT_BACKEDGE_POLL.class);
        // Tripping the interrupt flag zeroes the back-edge countdown, so a
        // pending cancellation reaches this re-entry at the next back-edge.
        if self.interrupt.is_set() {
            return Err(VmError::Interrupted);
        }
        // Compiled code decremented the fuel counter inline for each back-edge
        // since the last checkpoint and re-entered when it hit zero. Account for
        // that whole batch of work in one step and re-arm the counter, then
        // run the (possibly early-returning) budget checkpoint.
        self.work_budget_stats
            .record_work(self.jit_backedge_fuel_window);
        self.interrupt.arm_fuel(Self::JIT_BACKEDGE_POLL_BATCH);
        self.jit_backedge_fuel_window = Self::JIT_BACKEDGE_POLL_BATCH;
        // Optimized bodies the compiler threads finished are installed at the
        // isolate's loop polls and tier decisions.
        self.install_finished_optimized_compiles();
        // The poll owner chooses between an immediate rotation and a
        // handoff to the interpreter after materializing the OSR window.
        self.poll_work_budget_checkpoint()
    }

    /// Address of the inline back-edge fuel counter, handed to compiled code so
    /// it can decrement the countdown without a VM re-entry.
    pub fn jit_backedge_fuel_ptr(&mut self) -> *mut u64 {
        self.interrupt.fuel_ptr()
    }

    /// Address of the cooperative interrupt flag's backing byte, read inline
    /// where compiled code has no back-edge countdown to poll.
    #[must_use]
    pub fn jit_interrupt_flag_ptr(&self) -> *const u8 {
        self.interrupt.as_ptr()
    }

    pub(crate) fn record_jit_runtime_property_stub(&mut self) {
        self.record_jit_runtime_stub_class(native_abi::RuntimeStubClass::Reentrant);
        self.jit_runtime_stats.runtime_property_stubs = self
            .jit_runtime_stats
            .runtime_property_stubs
            .saturating_add(1);
    }

    pub(crate) fn record_jit_runtime_stub_class(&mut self, class: native_abi::RuntimeStubClass) {
        self.work_budget_stats
            .record_work(u64::from(class.work_units()));
        self.jit_runtime_stats.runtime_stub_transitions = self
            .jit_runtime_stats
            .runtime_stub_transitions
            .saturating_add(1);
        match class {
            native_abi::RuntimeStubClass::LeafNoAlloc => {
                self.jit_runtime_stats.leaf_stub_transitions = self
                    .jit_runtime_stats
                    .leaf_stub_transitions
                    .saturating_add(1);
            }
            native_abi::RuntimeStubClass::Alloc => {
                self.jit_runtime_stats.alloc_stub_transitions = self
                    .jit_runtime_stats
                    .alloc_stub_transitions
                    .saturating_add(1);
            }
            native_abi::RuntimeStubClass::Reentrant => {
                self.jit_runtime_stats.reentrant_stub_transitions = self
                    .jit_runtime_stats
                    .reentrant_stub_transitions
                    .saturating_add(1);
            }
        }
    }

    pub(crate) fn record_jit_alloc_value_stub_status(
        &mut self,
        status: native_abi::NativeResultStatus,
    ) {
        match status {
            native_abi::NativeResultStatus::Success => {
                self.jit_runtime_stats.alloc_value_stub_ok =
                    self.jit_runtime_stats.alloc_value_stub_ok.saturating_add(1);
            }
            native_abi::NativeResultStatus::SideExit => {
                self.jit_runtime_stats.alloc_value_stub_miss = self
                    .jit_runtime_stats
                    .alloc_value_stub_miss
                    .saturating_add(1);
            }
            native_abi::NativeResultStatus::OutOfMemory => {
                self.jit_runtime_stats.alloc_value_stub_out_of_memory = self
                    .jit_runtime_stats
                    .alloc_value_stub_out_of_memory
                    .saturating_add(1);
            }
            native_abi::NativeResultStatus::Throw
            | native_abi::NativeResultStatus::Continue
            | native_abi::NativeResultStatus::Yield
            | native_abi::NativeResultStatus::StackOverflow
            | native_abi::NativeResultStatus::Fatal => {
                self.jit_runtime_stats.alloc_value_stub_other = self
                    .jit_runtime_stats
                    .alloc_value_stub_other
                    .saturating_add(1);
            }
        }
    }

    pub(crate) fn record_runtime_microtask_drain_started(&mut self) {
        self.work_budget_stats.record_microtask_drain_started();
    }

    pub(crate) fn record_runtime_microtask_executed(&mut self) {
        self.work_budget_stats.record_microtask_executed();
    }
}
