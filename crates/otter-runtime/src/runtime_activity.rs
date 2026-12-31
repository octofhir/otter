//! Runtime event-loop activity accounting.
//!
//! Long-lived host resources such as servers, sockets, file watchers, and
//! request tasks participate in the runtime run-loop through ref/unref liveness
//! state. This module owns that generic accounting primitive; feature modules
//! should build on it instead of holding ad-hoc counters.
//!
//! # Contents
//! - [`RuntimeKeepAlive`] - idempotent liveness hold for a host resource.
//! - [`RuntimeTaskSpawner`] - isolate task delivery plus its shared resource account.
//! - [`RuntimeActivityAccounting`] - runtime-internal accounting sink.
//!
//! # Invariants
//! - The primitive stores no VM values and never calls into JavaScript.
//! - Every spawner clone carries the isolate's one shared resource account;
//!   host tasks do not create a parallel unobservable budget.
//! - Every spawner clone also carries the isolate's finite IPC-family account,
//!   so opening more channels cannot multiply the hard queue ceiling.
//! - Closing a hold is idempotent; dropping an open hold releases it as
//!   cancelled activity.
//! - Ref/unref semantics are generic runtime semantics, not HTTP-specific
//!   server state.
//!
//! # See also
//! - [`crate::event_loop::RuntimeLiveness`]
//! - [`crate::handle::RuntimeHandle`]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::event_loop::RuntimeLiveness;
use crate::{OtterError, ResourceAccount, Runtime};

/// Runtime-internal sink for event-loop activity counters.
pub(crate) trait RuntimeActivityAccounting: Send + Sync + 'static {
    /// Record one new host activity hold.
    fn retain_host_activity(&self, liveness: RuntimeLiveness);

    /// Record successful release of one host activity hold.
    fn complete_host_activity(&self, liveness: RuntimeLiveness);

    /// Record cancellation/drop release of one host activity hold.
    fn cancel_host_activity(&self, liveness: RuntimeLiveness);

    /// Move an open host activity hold between ref/unref classes.
    fn move_host_activity(&self, from: RuntimeLiveness, to: RuntimeLiveness);
}

/// Owned task that runs on the isolate event-loop thread.
///
/// Implementors must carry only owned, `Send` data. VM values and GC handles
/// must be reacquired on the isolate thread from runtime-managed roots.
pub trait RuntimeTask: Send + 'static {
    /// Execute this task during a runtime event-loop turn.
    fn run(self: Box<Self>, runtime: &mut Runtime) -> Result<(), OtterError>;

    /// Release isolate-local state if process exit suppresses this task.
    /// Ordinary owned-data tasks need no cleanup; tasks carrying persistent
    /// roots override this hook.
    fn cancel(self: Box<Self>, _runtime: &mut Runtime) {}
}

pub(crate) trait RuntimeTaskQueue: Send + Sync + 'static {
    fn enqueue_boxed(
        &self,
        task: Box<dyn RuntimeTask>,
        liveness: RuntimeLiveness,
    ) -> Result<(), OtterError>;

    /// Wait for bounded inbox capacity and enqueue one owned task.
    ///
    /// The future retains the only copy of the task until the inbox accepts it
    /// or closes. Implementations must use a capacity wake, never timer-based
    /// retry polling.
    fn enqueue_boxed_ordered(
        &self,
        task: Box<dyn RuntimeTask>,
        liveness: RuntimeLiveness,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'static>>;

    /// Reserve physically bounded terminal-completion capacity before an
    /// async native creates its Promise or starts its future.
    fn admit_boxed_guaranteed(
        &self,
        liveness: RuntimeLiveness,
    ) -> Result<otter_vm::host_completion::HostCompletionAdmission, OtterError>;

    /// Move the unique pre-effect admission into the shared wake-driven FIFO.
    fn enqueue_boxed_guaranteed(
        &self,
        admission: otter_vm::host_completion::HostCompletionAdmission,
        task: Box<dyn RuntimeTask>,
        outcome: otter_vm::host_completion::HostCompletionOutcome,
    ) -> Result<(), OtterError>;

    /// Consume a completion that finished synchronously on the isolate.
    fn finish_boxed_guaranteed(
        &self,
        admission: otter_vm::host_completion::HostCompletionAdmission,
        outcome: otter_vm::host_completion::HostCompletionOutcome,
    ) -> Result<(), OtterError>;
}

/// Cloneable sender for scheduling typed tasks onto the runtime event loop.
#[derive(Clone)]
pub struct RuntimeTaskSpawner {
    queue: Arc<dyn RuntimeTaskQueue>,
    accounting: Arc<dyn RuntimeActivityAccounting>,
    resources: ResourceAccount,
    ipc_resources: ResourceAccount,
    io_handle: Option<tokio::runtime::Handle>,
}

impl RuntimeTaskSpawner {
    pub(crate) fn new(
        queue: Arc<dyn RuntimeTaskQueue>,
        accounting: Arc<dyn RuntimeActivityAccounting>,
        resources: ResourceAccount,
        ipc_resources: ResourceAccount,
        io_handle: Option<tokio::runtime::Handle>,
    ) -> Self {
        Self {
            queue,
            accounting,
            resources,
            ipc_resources,
            io_handle,
        }
    }

    /// Clone the isolate's aggregate resource account for host-owned payloads.
    ///
    /// Extensions reserve on this account before retaining owned data across
    /// an async or isolate boundary. The clone shares the same ledger and does
    /// not create a new budget or capability decision.
    #[must_use]
    pub fn resource_account(&self) -> ResourceAccount {
        self.resources.clone()
    }

    pub(crate) fn ipc_resource_account(&self) -> ResourceAccount {
        self.ipc_resources.clone()
    }

    /// The shared Tokio runtime handle for host resources that own async IO
    /// (the HTTP server). `None` when the spawner was built without an event
    /// loop (unit tests). A server binds and accepts on this runtime so its
    /// connections are driven by the same executor as timers and fetch, keeping
    /// all VM re-entry on the isolate thread through [`Self::enqueue`].
    #[must_use]
    pub fn io_handle(&self) -> Option<tokio::runtime::Handle> {
        self.io_handle.clone()
    }

    /// Enqueue an owned task to run on the isolate event-loop thread.
    ///
    /// # Errors
    /// Returns [`OtterError`] when the runtime inbox is full or shutting down.
    pub fn enqueue(
        &self,
        task: impl RuntimeTask,
        liveness: RuntimeLiveness,
    ) -> Result<(), OtterError> {
        self.queue.enqueue_boxed(Box::new(task), liveness)
    }

    /// Deliver one task without dropping or reordering it.
    ///
    /// The isolate inbox is bounded; a burst of I/O completions can outrun
    /// the dispatch loop. The calling producer awaits one wake-driven capacity
    /// reservation and does not advance to its next event until this one is
    /// accepted, so per-producer ordering survives. Answers `false` when the
    /// isolate is shutting down and the producer should stop.
    pub async fn enqueue_ordered(&self, task: impl RuntimeTask, liveness: RuntimeLiveness) -> bool {
        self.queue
            .enqueue_boxed_ordered(Box::new(task), liveness)
            .await
    }

    /// Reserve bounded terminal-completion capacity before the effect that
    /// will eventually deliver a guaranteed task. Worker construction holds
    /// one admission as the pre-reserved terminal credit for its Error/Closed
    /// delivery.
    pub(crate) fn admit_guaranteed(
        &self,
        liveness: RuntimeLiveness,
    ) -> Result<otter_vm::host_completion::HostCompletionAdmission, OtterError> {
        self.queue.admit_boxed_guaranteed(liveness)
    }

    /// Deliver one task through the pre-reserved guaranteed admission. Cannot
    /// be lost to inbox pressure: the wake-driven guaranteed FIFO carries it
    /// when the bounded inbox is full.
    pub(crate) fn enqueue_guaranteed(
        &self,
        admission: otter_vm::host_completion::HostCompletionAdmission,
        task: impl RuntimeTask,
        outcome: otter_vm::host_completion::HostCompletionOutcome,
    ) -> Result<(), OtterError> {
        self.queue
            .enqueue_boxed_guaranteed(admission, Box::new(task), outcome)
    }

    fn finish_guaranteed(
        &self,
        admission: otter_vm::host_completion::HostCompletionAdmission,
        outcome: otter_vm::host_completion::HostCompletionOutcome,
    ) -> Result<(), OtterError> {
        self.queue.finish_boxed_guaranteed(admission, outcome)
    }

    /// Retain one long-lived host resource in the runtime liveness counters.
    #[must_use]
    pub fn retain_keep_alive(&self, liveness: RuntimeLiveness) -> RuntimeKeepAlive {
        RuntimeKeepAlive::retain(self.accounting.clone(), liveness)
    }
}

impl std::fmt::Debug for RuntimeTaskSpawner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeTaskSpawner").finish_non_exhaustive()
    }
}

/// Idempotent liveness hold for an open host resource.
///
/// An individual resource is either live or closed, and `ref`/`unref`
/// accounting is applied exactly once.
#[derive(Clone)]
pub struct RuntimeKeepAlive {
    inner: Arc<RuntimeKeepAliveInner>,
}

struct RuntimeKeepAliveInner {
    accounting: Arc<dyn RuntimeActivityAccounting>,
    liveness: Mutex<RuntimeLiveness>,
    closed: AtomicBool,
}

impl RuntimeKeepAlive {
    pub(crate) fn retain(
        accounting: Arc<dyn RuntimeActivityAccounting>,
        liveness: RuntimeLiveness,
    ) -> Self {
        accounting.retain_host_activity(liveness);
        Self {
            inner: Arc::new(RuntimeKeepAliveInner {
                accounting,
                liveness: Mutex::new(liveness),
                closed: AtomicBool::new(false),
            }),
        }
    }

    /// Release this resource's liveness hold. Safe to call more than once.
    pub fn close(&self) {
        if !self.inner.closed.swap(true, Ordering::AcqRel) {
            let liveness = *self
                .inner
                .liveness
                .lock()
                .expect("runtime keep-alive liveness poisoned");
            self.inner.accounting.complete_host_activity(liveness);
        }
    }

    /// Switch this hold to referenced liveness. Idempotent.
    pub fn ref_(&self) {
        self.set_liveness(RuntimeLiveness::Ref);
    }

    /// Switch this hold to unreferenced liveness. Idempotent.
    pub fn unref(&self) {
        self.set_liveness(RuntimeLiveness::Unref);
    }

    fn set_liveness(&self, next: RuntimeLiveness) {
        if self.is_closed() {
            return;
        }
        let mut current = self
            .inner
            .liveness
            .lock()
            .expect("runtime keep-alive liveness poisoned");
        if *current == next || self.is_closed() {
            return;
        }
        self.inner.accounting.move_host_activity(*current, next);
        *current = next;
    }

    /// `true` once [`Self::close`] or drop released the liveness hold.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    /// The current ref/unref class of this hold.
    #[must_use]
    pub fn liveness(&self) -> RuntimeLiveness {
        *self
            .inner
            .liveness
            .lock()
            .expect("runtime keep-alive liveness poisoned")
    }
}

impl Drop for RuntimeKeepAliveInner {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let liveness = *self
                .liveness
                .lock()
                .expect("runtime keep-alive liveness poisoned");
            self.accounting.cancel_host_activity(liveness);
        }
    }
}

impl std::fmt::Debug for RuntimeKeepAlive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeKeepAlive")
            .field("liveness", &self.liveness())
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// [`otter_vm::host_completion::HostCompletionSink`] over the task
/// spawner: futures ride the shared Tokio runtime, completion jobs
/// ride the inbox as [`RuntimeTask`]s, and liveness holds map to
/// [`RuntimeKeepAlive`] so the event loop stays up until the settle
/// arrives. Installed per isolate by the runner, like the timer
/// scheduler.
pub(crate) struct SpawnerCompletionSink {
    pub(crate) order: Option<std::sync::Weak<crate::completion_order::CompletionOrder>>,
    pub(crate) spawner: RuntimeTaskSpawner,
}

impl SpawnerCompletionSink {
    fn delivery_order(
        &self,
    ) -> Result<Option<Arc<crate::completion_order::CompletionOrder>>, String> {
        self.order
            .as_ref()
            .map(|weak| {
                weak.upgrade()
                    .ok_or_else(|| "host completion queue closed".to_owned())
            })
            .transpose()
    }
}

struct HostCompletionTask {
    job: otter_vm::host_completion::HostCompletionJob,
}

impl RuntimeTask for HostCompletionTask {
    fn run(self: Box<Self>, runtime: &mut crate::Runtime) -> Result<(), OtterError> {
        runtime.run_host_completion(self.job)
    }

    fn cancel(self: Box<Self>, runtime: &mut crate::Runtime) {
        runtime.cancel_host_completion(self.job);
    }
}

impl otter_vm::host_completion::HostCompletionSink for SpawnerCompletionSink {
    fn spawn(&self, future: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>) {
        if let Some(handle) = self.spawner.io_handle() {
            handle.spawn(future);
        }
        // No event loop (direct-mode embedding): the future is dropped
        // and its completer's Drop releases the promise root — the
        // promise stays pending, matching the timers behavior in
        // loop-less embeddings.
    }

    fn complete(
        &self,
        admission: otter_vm::host_completion::HostCompletionAdmission,
        job: otter_vm::host_completion::HostCompletionJob,
        outcome: otter_vm::host_completion::HostCompletionOutcome,
    ) -> Result<(), String> {
        if let Some(order) = self.delivery_order()? {
            let spawner = self.spawner.clone();
            return order.post(admission, move |credit| {
                // The ticket was validated against this sink. The owned
                // guaranteed credit already includes the bounded inbox slot.
                spawner
                    .enqueue_guaranteed(credit, HostCompletionTask { job }, outcome)
                    .expect("admission from this isolate's completion pool");
            });
        }
        self.spawner
            .enqueue_guaranteed(admission, HostCompletionTask { job }, outcome)
            .map_err(|error| error.to_string())
    }

    fn finish_inline(
        &self,
        admission: otter_vm::host_completion::HostCompletionAdmission,
        outcome: otter_vm::host_completion::HostCompletionOutcome,
    ) -> Result<(), String> {
        let admission = match self.delivery_order()? {
            Some(order) => order.inline(admission)?,
            None => admission,
        };
        self.spawner
            .finish_guaranteed(admission, outcome)
            .map_err(|error| error.to_string())
    }

    fn admit(&self) -> Result<otter_vm::host_completion::HostCompletionAdmission, String> {
        let credit = self
            .spawner
            .admit_guaranteed(RuntimeLiveness::Ref)
            .map_err(|error| error.to_string())?;
        match self.delivery_order()? {
            Some(order) => order.admit(credit),
            None => Ok(credit),
        }
    }

    fn with_executor_context(&self, f: &mut dyn FnMut()) {
        match self.spawner.io_handle() {
            Some(handle) => {
                let _guard = handle.enter();
                f();
            }
            None => f(),
        }
    }
}
