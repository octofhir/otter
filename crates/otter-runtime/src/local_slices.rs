//! Cooperative direct execution on a host-owned thread.
//!
//! # Contents
//! [`Runtime::run_script_with_yields`] releases the caller to its local
//! executor between VM work slices. Deferred scripts and individual
//! microtasks can return a quiescent stack before a portable checkpoint.
//!
//! # Invariants
//! The future owns the runtime until completion. The native stack is
//! admitted before compilation and stays charged through cancellation.
//! The host only sees copied statistics while the VM is suspended.
//!
//! # See also
//! [`crate::RuntimeHandle::run_script_with_yields`] for dedicated threads.

use crate::{
    DiagnosticCode, ExecutionResult, OtterError, RUNTIME_THREAD_STACK_BYTES, ResourceClass,
    Runtime, SourceInput, WorkBudgetStats, WorkSliceDecision,
};
use otter_vm::local_execution::LocalExecution;
use std::{future::Future, ops::ControlFlow};

impl Runtime {
    /// Run on a local executor, returning the isolate and its script result.
    ///
    /// Set a per-slice limit and [`crate::WorkBudgetExceededAction::Yield`].
    /// The future is thread-pinned. Each pause returns control to the host
    /// without parking a thread. A stop decision returns the interrupted
    /// isolate. Dropping this future cancels the command and drops the isolate.
    /// A direct timeout or interrupt wakes a pending host decision.
    ///
    /// # Errors
    /// The result reports invalid budgets, stack admission failures and
    /// ordinary script errors. The runtime is returned in all three cases.
    pub async fn run_script_with_yields<F, Fut>(
        self: Box<Self>,
        source: SourceInput,
        specifier: &str,
        decide: F,
    ) -> (Box<Self>, Result<ExecutionResult, OtterError>)
    where
        F: FnMut(WorkBudgetStats) -> Fut,
        Fut: Future<Output = WorkSliceDecision>,
    {
        let specifier = specifier.to_owned();
        self.with_work_slices(decide, move |runtime| {
            runtime.run_script(source, &specifier)
        })
        .await
    }

    /// Run [`Self::run_script_deferred`] cooperatively. Pending jobs remain
    /// available for capture when the returned runtime has released its stack.
    ///
    /// # Errors
    /// Reports the same budget, stack and guest errors as [`Self::run_script_with_yields`].
    pub async fn run_script_deferred_with_yields<F, Fut>(
        self: Box<Self>,
        source: SourceInput,
        specifier: &str,
        decide: F,
    ) -> (Box<Self>, Result<(), OtterError>)
    where
        F: FnMut(WorkBudgetStats) -> Fut,
        Fut: Future<Output = WorkSliceDecision>,
    {
        let specifier = specifier.to_owned();
        self.with_work_slices(decide, move |runtime| {
            runtime.run_script_deferred(source, &specifier)
        })
        .await
    }

    /// Run [`Self::run_one_microtask`] with cooperative pauses inside the job.
    /// Only the returned runtime can be checkpointed between jobs.
    ///
    /// # Errors
    /// Reports admission, interruption and job failures.
    pub async fn run_one_microtask_with_yields<F, Fut>(
        self: Box<Self>,
        decide: F,
    ) -> (Box<Self>, Result<bool, OtterError>)
    where
        F: FnMut(WorkBudgetStats) -> Fut,
        Fut: Future<Output = WorkSliceDecision>,
    {
        self.with_work_slices(decide, Self::run_one_microtask).await
    }

    async fn with_work_slices<T: 'static, F, Fut>(
        self: Box<Self>,
        mut decide: F,
        run: impl FnOnce(&mut Self) -> Result<T, OtterError> + 'static,
    ) -> (Box<Self>, Result<T, OtterError>)
    where
        F: FnMut(WorkBudgetStats) -> Fut,
        Fut: Future<Output = WorkSliceDecision>,
    {
        if let Err(error) = crate::work_slices::validate_budget(self.work_budget()) {
            return (self, Err(error));
        }
        let _stack = match self.resource_account().reserve_exact(
            ResourceClass::WorkerStackBytes,
            RUNTIME_THREAD_STACK_BYTES as u64,
        ) {
            Ok(lease) => lease,
            Err(error) => return (self, Err(error.into())),
        };
        let interrupt = self.interp.interrupt_handle();
        let task = LocalExecution::new(
            RUNTIME_THREAD_STACK_BYTES,
            self,
            move |mut runtime, gate| {
                runtime.interp.set_work_slice_gate(Some(gate));
                let result = run(&mut runtime);
                runtime.interp.set_work_slice_gate(None);
                (runtime, result)
            },
        );
        let mut task = match task {
            Ok(task) => task,
            Err((runtime, error)) => {
                return (
                    runtime,
                    Err(OtterError::Internal {
                        code: DiagnosticCode::RuntimeBackpressure.as_str().to_owned(),
                        message: format!("cannot allocate script stack: {error}"),
                    }),
                );
            }
        };
        let mut proceed = true;
        loop {
            match task.resume(proceed) {
                ControlFlow::Break(outcome) => return outcome,
                ControlFlow::Continue(stats) => {
                    proceed = interrupt.until_interrupted(decide(stats)).await
                        == Some(WorkSliceDecision::Resume);
                    if proceed {
                        tokio::task::yield_now().await;
                    }
                }
            }
        }
    }
}
