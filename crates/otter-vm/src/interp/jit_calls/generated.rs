//! Cold policy and diagnostics for side exits of entered generations.
//!
//! # Contents
//! - [`Interpreter::note_entered_generation_deopt`] — validates one exact
//!   generated code generation, emits its structured deopt event, and feeds
//!   the shared source-site exit policy and outer feedback transaction.
//!
//! # Invariants
//! - This module runs only after a generation entered through the call
//!   trampoline reports a side exit. Successful calls never transition
//!   through the VM.
//! - Callee identity and tier come from the exact retained
//!   [`crate::native_abi::CodeEntryCell`] generation, and the published frame
//!   must agree with it before diagnostics or policy state changes.
//! - The exit is charged to the generation that took it; the caller that
//!   entered it is not consulted.
//! - Counted cold exits mark the existing outer feedback transaction pending,
//!   including Graph-only chains without hot entry accounting.
//! - A baseline back-edge poll that hands its loop to the interpreter is a
//!   transition, not a deopt: it is neither counted in the generation's
//!   feedback nor charged to the entry bail policy, as at interpreter entry.
//! - Only a current exact generation charges exit policy. Old active exits
//!   still report history and new source widening, which retires changed
//!   source guards rather than unrelated replacement bodies.
//! - Event construction remains lazy and allocation-free while JIT event
//!   capture is disabled.
//!
//! # See also
//! - `deopt` — materializes and resumes the already-started callee.
//! - [`crate::jit_registry`] — owns retained exact-generation entry cells.

use crate::{
    ExecutionContext, Interpreter, VmError,
    jit_debug::{JitDebugEvent, JitDebugTier},
    native_abi::{Frame, NativeFrameKind},
};

impl Interpreter {
    /// Record one exact entered-generation deopt and apply its bail policy.
    pub(crate) fn note_entered_generation_deopt(
        &mut self,
        context: &ExecutionContext,
        callee: &Frame,
        exit: crate::native_abi::SideExit,
    ) -> Result<(), VmError> {
        let callee_code_object_id = u64::from(callee.code_object_id);
        if callee_code_object_id == 0 {
            return Err(VmError::InvalidOperand);
        }
        // A baseline back-edge poll handing its loop to the interpreter (a
        // relink or an OSR hand-off) is a transition, not a failed operation.
        let scheduling = self
            .frame_cold(callee)
            .is_some_and(|cold| cold.yield_on_optimized_exit);
        if scheduling
            && (callee.header.kind != NativeFrameKind::Optimizing || !Self::is_poll_handoff(exit))
        {
            return Err(VmError::InvalidOperand);
        }
        let handoff = scheduling
            || (callee.header.kind == NativeFrameKind::Baseline && Self::is_poll_handoff(exit));
        let Some(state) = self.jit_code_registry.generated_exit_state(
            callee_code_object_id,
            callee.header.function_id,
            callee.header.kind,
            !handoff,
        ) else {
            return Err(VmError::InvalidOperand);
        };
        if state.function_id != callee.header.function_id || state.tier != callee.header.kind {
            return Err(VmError::InvalidOperand);
        }

        // The exact generation is verified. An intentional pause must
        // neither emit a deopt event nor train the optimizing bail policy.
        if scheduling {
            return Ok(());
        }

        let tier = match state.tier {
            NativeFrameKind::Baseline => JitDebugTier::Template,
            NativeFrameKind::Optimizing => JitDebugTier::Optimizing,
            NativeFrameKind::Interpreter | NativeFrameKind::Host => {
                return Err(VmError::InvalidOperand);
            }
        };
        // Graph entries omit hot entry accounting and its dirty store. A
        // counted cold exit must still reach the outer reconciliation pass.
        if !handoff {
            self.jit_generated_feedback_pending = true;
        }
        let callee_function_id = callee.header.function_id;
        let callee_resume_pc = callee.header.pc;
        self.record_jit_debug_event(crate::jit_debug::Observation::GenerationDeopt, || {
            JitDebugEvent::EnteredGenerationDeopt {
                callee_function_id,
                callee_code_object_id,
                callee_tier: tier,
                callee_resume_pc,
                exit_reason: exit.reason(),
                exit_action: exit.action(),
            }
        });

        // An optimizing generation that exits is a round trip on every entry
        // that reaches it, wherever that entry came from. Generated linkage is
        // an entry like any other, so it charges the same bounded
        // reoptimization budget the interpreter's entry paths do.
        if state.tier == NativeFrameKind::Optimizing {
            // An entry-guard exit leaves the actual parameters in the callee's
            // published window.
            let param_count = context
                .for_function(callee_function_id)
                .ok()
                .and_then(|owner| {
                    owner
                        .exec_function(callee_function_id)
                        .map(|f| f.param_count)
                })
                .map_or(0, usize::from)
                .min(usize::from(callee.header.register_count));
            let parameters = (0..param_count)
                .map(|index| {
                    // SAFETY: the stack-owned callee window is live and
                    // initialized for `register_count` tagged slots until the
                    // deoptimizer consumes it.
                    crate::Value::from_abi_bits(unsafe {
                        std::ptr::read((callee.register_base() as *const u64).add(index))
                    })
                })
                .collect::<smallvec::SmallVec<[crate::Value; 8]>>();
            let parameters_widened =
                self.widen_exited_parameters(callee_function_id, exit, &parameters);
            // The shared optimizing-exit owner also applies the one-way
            // arithmetic widening, so a later generation cannot repeat an
            // overflow or negative-zero speculation.
            self.note_jit_optimized_bail(
                context,
                callee_function_id,
                callee_code_object_id,
                exit,
                parameters_widened,
            );
            return Ok(());
        }

        self.note_receiver_allocation_exit(exit);
        // Only a linked generation may charge the shared cost policy:
        // invalidation unlinks it, while already-active callers can still
        // report later deopts during unwind.
        if state.tier == NativeFrameKind::Baseline && state.linked && !handoff {
            self.note_jit_entry_bail(context, callee_function_id);
        }
        Ok(())
    }
}
