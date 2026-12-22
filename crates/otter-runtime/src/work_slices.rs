//! Host admission between cooperative slices of a managed script.
//!
//! # Contents
//! [`WorkSliceDecision`] and the command-local request and reply channels.
//!
//! # Invariants
//! Only the isolate thread parks. Each command owns one pair of channels.
//! The isolate consumes a decision before sending another request, so at
//! most one decision can be outstanding. Dropping the host future
//! disconnects the wait, and an interrupt
//! breaks it even when the host decision is pending. No VM values cross.
//!
//! # See also
//! [`crate::RuntimeHandle::run_script_with_yields`]

use std::future::Future;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::Duration;

use otter_vm::{InterruptFlag, work_budget::WorkSliceGate};
use tokio::sync::mpsc;

use crate::{ConfigError, OtterError, WorkBudget, WorkBudgetExceededAction, WorkBudgetStats};

/// Host response to a completed cooperative slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkSliceDecision {
    /// Allow the same turn to continue with a fresh slice.
    Resume,
    /// End the command with [`OtterError::Interrupted`].
    Stop,
}

struct Gate {
    requests: mpsc::Sender<WorkBudgetStats>,
    replies: Receiver<WorkSliceDecision>,
}

impl WorkSliceGate for Gate {
    fn resume(&self, stats: WorkBudgetStats, interrupt: &InterruptFlag) -> bool {
        if self.requests.try_send(stats).is_err() {
            return false;
        }
        // An interrupt can arrive independently of the host task (shutdown,
        // explicit cancellation). A decision or sender drop wakes us at once.
        while !interrupt.is_set() {
            match self.replies.recv_timeout(Duration::from_millis(10)) {
                Ok(decision) => return decision == WorkSliceDecision::Resume,
                Err(RecvTimeoutError::Disconnected) => return false,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        false
    }
}

pub(crate) struct Decisions {
    requests: mpsc::Receiver<WorkBudgetStats>,
    replies: SyncSender<WorkSliceDecision>,
}

impl Decisions {
    pub(crate) fn new(budget: WorkBudget) -> Result<(Box<dyn WorkSliceGate>, Self), OtterError> {
        validate_budget(budget)?;
        let (requests, incoming) = mpsc::channel(1);
        let (replies, decisions) = sync_channel(1);
        Ok((
            Box::new(Gate {
                requests,
                replies: decisions,
            }),
            Self {
                requests: incoming,
                replies,
            },
        ))
    }

    pub(crate) async fn serve<F, Fut>(mut self, mut decide: F)
    where
        F: FnMut(WorkBudgetStats) -> Fut,
        Fut: Future<Output = WorkSliceDecision>,
    {
        while let Some(stats) = self.requests.recv().await {
            let decision = decide(stats).await;
            if self.replies.try_send(decision).is_err() || decision == WorkSliceDecision::Stop {
                break;
            }
        }
    }
}

pub(super) fn validate_budget(budget: WorkBudget) -> Result<(), OtterError> {
    if budget.on_exceeded != WorkBudgetExceededAction::Yield
        || (budget.max_work_units_per_turn.is_none()
            && budget.max_allocated_bytes_per_turn.is_none()
            && budget.max_host_ops_per_turn.is_none()
            && budget.max_turn_nanos.is_none())
    {
        return Err(OtterError::Config {
            reason: ConfigError::MissingYieldLimit,
        });
    }
    Ok(())
}
