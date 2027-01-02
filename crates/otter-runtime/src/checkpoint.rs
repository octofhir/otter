//! Rooted script, module and process completion across runtime checkpoints.
//!
//! # Contents
//! - The single fatal/escaping-OOM checkpoint predicate.
//! - [run_rooted] publishes the completion before a checkpoint can collect.
//! - [run_in_realm] renders a result before leaving the selected realm.
//! - [Runtime::finish_direct_turn] keeps the root through the direct import pump.
//!
//! # Invariants
//! - Structural and control failures use the VM's canonical `is_fatal` policy.
//! - An escaping actual OOM also stops further JavaScript execution in this turn;
//!   a caught OOM whose script succeeds still permits the normal checkpoint.
//! - Catchable script errors still reach the checkpoint; the existing script
//!   error precedence is unchanged.
//! - No queue is cancelled or copied. Unexecuted jobs stay in the existing VM
//!   queue with their original context and roots. A deliberate later direct
//!   Runtime turn executes its script before resuming those jobs. Layer B process
//!   exit and task cancellation remain owned by the isolate runner.
//!
//! # See also
//! - [`otter_vm::VmError::is_fatal`]
//! - [`crate::Runtime::run_script`]

use crate::{ExecutionResult, OtterError, Runtime};
use otter_vm::{ExecutionContext, Interpreter, PersistentRootId, RunError, VmError};
use std::time::Instant;

pub(crate) fn stops(error: &VmError) -> bool {
    error.is_fatal() || matches!(error, VmError::OutOfMemory { .. })
}

/// Keep the prior completion untouched while deciding whether to enter JS jobs.
pub(crate) fn after_script<T>(
    script: &Result<T, RunError>,
    drain: impl FnOnce() -> Result<(), RunError>,
) -> Result<(), RunError> {
    if script
        .as_ref()
        .err()
        .is_some_and(|error| stops(&error.error))
    {
        return Ok(());
    }
    drain()
}

/// The activation stops owning the result when run returns. Nothing that
/// can collect may intervene before the persistent root is installed.
pub(super) fn run_rooted(
    interp: &mut Interpreter,
    context: &ExecutionContext,
) -> Result<PersistentRootId, RunError> {
    interp
        .run(context)
        .map(|value| interp.persistent_root_insert(value))
}

/// A failed script owns the diagnostic even if a queued job also failed.
/// A failed checkpoint consumes any successful script's root here.
fn settled(
    interp: &mut Interpreter,
    outcome: Result<PersistentRootId, RunError>,
    drain: Result<(), RunError>,
) -> Result<PersistentRootId, RunError> {
    let root = outcome?;
    if let Err(error) = drain {
        interp.persistent_root_remove(root);
        return Err(error);
    }
    Ok(root)
}

fn render(
    interp: &mut Interpreter,
    outcome: Result<PersistentRootId, RunError>,
    started: Instant,
) -> Result<ExecutionResult, RunError> {
    match outcome {
        Err(RunError {
            error: VmError::Exit { code },
            ..
        }) => Ok(ExecutionResult::from_exit_code(code, started.elapsed())),
        Err(error) => Err(error),
        Ok(root) => {
            let value = interp
                .persistent_root_remove(root)
                .ok_or_else(|| RunError::bare(VmError::InvalidOperand))?;
            Ok(
                ExecutionResult::from_vm_value(value, started.elapsed(), interp.gc_heap())
                    .with_exit_code(crate::process::exit_code(interp)),
            )
        }
    }
}

/// The import pump runs in the owning runtime after leaving the realm.
/// No VM handle escapes the realm switch.
pub(super) fn run_in_realm(
    interp: &mut Interpreter,
    context: &ExecutionContext,
    started: Instant,
) -> Result<ExecutionResult, RunError> {
    let outcome = run_rooted(interp, context);
    let drain = after_script(&outcome, || interp.drain_microtasks(|_, _| Ok(false)));
    let settled = settled(interp, outcome, drain);
    render(interp, settled, started)
}

impl Runtime {
    /// Keep a successful completion rooted through all queued work. The
    /// caller consumes the root for rendering or a native value callback.
    pub(super) fn settle_direct_turn(
        &mut self,
        outcome: Result<PersistentRootId, RunError>,
    ) -> Result<Result<PersistentRootId, RunError>, OtterError> {
        let drain = after_script(&outcome, || self.drain_microtasks_dispatching_uncaught());
        let settled = settled(&mut self.interp, outcome, drain);
        if let Ok(root) = &settled
            && let Err(error) = self.pump_layer_a_dynamic_imports()
        {
            self.interp.persistent_root_remove(*root);
            return Err(error);
        }
        Ok(settled)
    }

    pub(super) fn finish_direct_turn(
        &mut self,
        outcome: Result<PersistentRootId, RunError>,
        started: Instant,
    ) -> Result<ExecutionResult, OtterError> {
        let outcome = self.settle_direct_turn(outcome)?;
        render(&mut self.interp, outcome, started).map_err(|error| {
            crate::enrich_runtime_diagnostic_with_cause(
                &mut self.interp,
                crate::map_vm_error(error),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fatal_or_escaping_oom_preserves_the_prior_completion_without_entering_drain() {
        for error in [
            VmError::InvalidOperand,
            VmError::MissingReturn,
            VmError::Exit { code: 27 },
            VmError::Interrupted,
            VmError::BudgetExceeded,
            VmError::OutOfMemory {
                requested_bytes: 817,
                heap_limit_bytes: 16384,
            },
        ] {
            let script: Result<(), RunError> = Err(RunError::bare(error));
            after_script(&script, || panic!("fatal completion entered JS checkpoint"))
                .expect("prior completion skips checkpoint");
            assert_eq!(script.as_ref().unwrap_err().error, error);
        }
    }

    #[test]
    fn successful_and_catchable_completions_enter_the_existing_drain_once() {
        for script in [Ok(()), Err(RunError::bare(VmError::Uncaught))] {
            let mut entered = 0;
            let drained = after_script(&script, || {
                entered += 1;
                Err(RunError::bare(VmError::MissingReturn))
            });
            assert_eq!(entered, 1);
            assert_eq!(drained.unwrap_err().error, VmError::MissingReturn);
        }
    }
}
