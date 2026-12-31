//! Compiled-loop polling and runtime transition counters.
//!
//! # Contents
//! - Fuel and interrupt access for generated loops.
//! - Runtime stub counts by class and allocation result.
//!
//! # Invariants
//! Each backedge batch is charged once before the shared budget poll.
//! The compiled caller owns any handoff to a reconstructed frame.
//!
//! # See also
//! [crate::work_budget] owns slice lifetime, policy and native charges.

use crate::work_budget::WorkBudgetCheckpoint;
use crate::*;

impl Interpreter {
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
}
