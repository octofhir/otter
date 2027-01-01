//! Microtask queue for isolate-local promise and finalization jobs.
//!
//! # Why this shape
//!
//! This queue deliberately stays isolate-local. `Microtask` records
//! carry [`crate::Value`] and owned suspended frame state, both of
//! which can contain GC handles. Host async work must therefore post
//! owned runtime messages through `otter-runtime` and re-enter the
//! isolate before enqueueing a `Microtask`; there is no public
//! cross-thread `Sender<Microtask>` surface.
//!
//! The heap owns a single FIFO. Its admitted prefix is the current
//! generation. Appending never changes that boundary, including while
//! callbacks enqueue more jobs or a budget checkpoint collects.
//!
//! # Drain semantics
//!
//! - Every waiting job remains visible to collection in FIFO order.
//! - A host step admits only the first pending job.
//! - An active drain excludes nested drains even after its last pop.
//! - Ending an interrupted drain releases the prefix in constant time.
//! - Once drained, a queue returns oversized buffers to the allocator.
//! - **Work-budget checkpoint**: each task debits the isolate's unified
//!   [`crate::WorkBudget`]. Yield mode rotates the owning work slice between
//!   tasks without allowing a later macrotask to overtake the drain.
//! - **Exception policy**: an escaping error stops this checkpoint and leaves
//!   later jobs queue-owned for a deliberate later turn. Promise reaction
//!   failures reject their capability through the canonical fallible owner.
//!
//! # Invariants
//! - Async resumes recover the generator owner from the frame’s cold record.
//! - Each job owns its admitted realm and traced async context. Dispatch never
//!   substitutes the latest script context or drain realm.
//! - The suspended ambient async context is rooted while a job runs and is
//!   restored on success and failure.
//! - Disposed-origin jobs are consumed without invoking JavaScript.
//!
//! # Contents
//! - [`Microtask`] — job metadata and exactly one typed payload.
//! - [`MicrotaskQueue`] — sync deque + drain state.
//! - `globals` — core `queueMicrotask` spec and bootstrap installer.
//!
//! # See also
//! - [Event loop](../../../docs/book/src/engine/event-loop.md)

mod globals;
mod ownership;

pub(crate) use globals::Intrinsic;

use crate::frame_state::FrameEdges;
use std::cell::{Ref, RefCell};
use std::collections::VecDeque;

use smallvec::SmallVec;

use crate::Value;
use crate::execution_context::ExecutionContext;

/// Scheduling metadata is common to every job. Operands belong exclusively
/// to the selected operation and move directly to the dispatcher.
#[derive(Debug)]
pub struct Microtask {
    pub(crate) context: Option<ExecutionContext>,
    pub(crate) realm_id: u32,
    pub(crate) async_context: Value,
    pub(crate) kind: MicrotaskKind,
}

#[derive(Debug)]
pub(crate) enum MicrotaskKind {
    /// Ordinary callbacks and reaction handlers enter with undefined this.
    Call {
        callee: Value,
        args: SmallVec<[Value; 8]>,
        capability: Option<crate::PromiseCapability>,
    },
    /// Handler-less reactions settle the downstream promise directly.
    PassThrough {
        capability: crate::PromiseCapability,
        outcome: Result<Value, Value>,
    },
    /// §27.2.2.2 PromiseResolveThenableJob.
    ResolveThenable {
        then: Value,
        thenable: Value,
        promise: Value,
    },
    FinalizationCallback {
        callback: Value,
        held_value: Value,
    },
    /// §27.7.5.3 Await. Rejection is injected at the suspension PC.
    AsyncResume {
        frame: Box<crate::PreparedCall>,
        await_dst: u16,
        outcome: Result<Value, Value>,
    },
}

/// The dispatcher mutates each generation through exclusive access. GC
/// borrows queued records only for the synchronous duration of its walk.
/// No queue borrow survives dispatch into user code.
#[derive(Debug, Default)]
pub struct MicrotaskQueue {
    jobs: RefCell<VecDeque<Microtask>>,
    /// Zero between drains. An active drain counts itself plus the
    /// unexecuted prefix, so its last callback still excludes reentry.
    /// A deque of nonzero-sized jobs cannot reach usize::MAX elements.
    drain: usize,
    generation: u64,
}

impl MicrotaskQueue {
    // Keep small FIFOs warm without pinning an arbitrarily large burst
    // of settled promises in an otherwise quiescent isolate.
    const RETAINED_JOBS: usize = (64 * 1024) / size_of::<Microtask>();

    /// Start with an empty FIFO and no active drain.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a job is waiting beyond the active generation.
    #[must_use]
    pub fn has_pending_sync(&self) -> bool {
        self.jobs.borrow().len() > self.drain.saturating_sub(1)
    }

    /// Borrow a stable FIFO only between drains, including after an error.
    pub(crate) fn checkpoint_jobs(&self) -> Option<Ref<'_, VecDeque<Microtask>>> {
        (self.drain == 0).then(|| self.jobs.borrow())
    }

    /// Number of admitted generations, including single steps.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Append a job for the next generation.
    pub fn enqueue(&mut self, task: Microtask) {
        self.jobs.get_mut().push_back(task);
    }

    /// Admit all pending jobs unless a drain is already running.
    pub fn begin_drain(&mut self) -> Option<usize> {
        if self.drain != 0 {
            return None;
        }
        Some(self.next_generation())
    }

    pub(crate) fn begin_step(&mut self) -> bool {
        if self.drain != 0 || self.jobs.get_mut().is_empty() {
            return false;
        }
        self.admit(1);
        true
    }

    pub(crate) fn next_generation(&mut self) -> usize {
        let count = self.jobs.get_mut().len();
        self.admit(count);
        count
    }

    fn admit(&mut self, count: usize) {
        debug_assert!(!self.has_in_flight());
        self.generation += 1;
        self.drain = count + 1;
    }

    pub(crate) fn has_in_flight(&self) -> bool {
        self.drain > 1
    }

    /// Dequeue only from the admitted prefix.
    pub fn next_in_flight(&mut self) -> Option<Microtask> {
        if !self.has_in_flight() {
            return None;
        }
        self.drain -= 1;
        self.jobs.get_mut().pop_front()
    }

    /// Unexecuted jobs already precede any new arrivals.
    pub fn end_drain(&mut self) {
        debug_assert_ne!(self.drain, 0);
        self.drain = 0;
        let jobs = self.jobs.get_mut();
        if jobs.capacity() > Self::RETAINED_JOBS && jobs.is_empty() {
            *jobs = VecDeque::new();
        }
    }

    /// Include both admitted and newly enqueued jobs.
    #[must_use]
    pub fn has_any_pending(&self) -> bool {
        !self.jobs.borrow().is_empty()
    }

    #[doc(hidden)]
    pub fn clear_for_tests(&mut self) {
        self.jobs.get_mut().clear();
        self.drain = 0;
    }
}

impl Microtask {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        use crate::code_liveness::visit_value;
        visit_value(&self.async_context, visitor);
        let capability = match &self.kind {
            MicrotaskKind::Call {
                callee,
                args,
                capability,
            } => {
                visit_value(callee, visitor);
                for value in args {
                    visit_value(value, visitor);
                }
                capability.as_ref()
            }
            MicrotaskKind::PassThrough {
                capability,
                outcome: Ok(value) | Err(value),
            } => {
                visit_value(value, visitor);
                Some(capability)
            }
            MicrotaskKind::ResolveThenable {
                then,
                thenable,
                promise,
            } => {
                for value in [then, thenable, promise] {
                    visit_value(value, visitor);
                }
                None
            }
            MicrotaskKind::FinalizationCallback {
                callback,
                held_value,
            } => {
                visit_value(callback, visitor);
                visit_value(held_value, visitor);
                None
            }
            MicrotaskKind::AsyncResume {
                frame,
                outcome: Ok(value) | Err(value),
                ..
            } => {
                frame.visit_function_ids(visitor);
                visit_value(value, visitor);
                None
            }
        };
        if let Some(capability) = capability {
            capability.visit_function_ids(visitor);
        }
    }

    pub(crate) fn trace_roots(&mut self, visitor: &mut otter_gc::RootTrace<'_>) {
        visitor.value(&mut self.async_context);
        let capability = match &mut self.kind {
            MicrotaskKind::Call {
                callee,
                args,
                capability,
            } => {
                visitor.value(callee);
                for value in args {
                    visitor.value(value);
                }
                capability.as_mut()
            }
            MicrotaskKind::PassThrough {
                capability,
                outcome: Ok(value) | Err(value),
            } => {
                visitor.value(value);
                Some(capability)
            }
            MicrotaskKind::ResolveThenable {
                then,
                thenable,
                promise,
            } => {
                for value in [then, thenable, promise] {
                    visitor.value(value);
                }
                None
            }
            MicrotaskKind::FinalizationCallback {
                callback,
                held_value,
            } => {
                visitor.value(callback);
                visitor.value(held_value);
                None
            }
            MicrotaskKind::AsyncResume {
                frame,
                outcome: Ok(value) | Err(value),
                ..
            } => {
                frame.trace_slots(visitor);
                visitor.value(value);
                None
            }
        };
        if let Some(capability) = capability {
            capability.trace_slots(visitor);
        }
    }
}

impl MicrotaskQueue {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        for task in self.jobs.borrow().iter() {
            task.visit_function_ids(visitor);
        }
    }

    pub(crate) fn trace_roots(&self, visitor: &mut otter_gc::RootTrace<'_>) {
        for task in self.jobs.borrow_mut().iter_mut() {
            task.trace_roots(visitor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_for(n: i32) -> Microtask {
        Microtask {
            context: None,
            realm_id: 0,
            async_context: Value::undefined(),
            kind: MicrotaskKind::Call {
                callee: Value::number_i32(n),
                args: SmallVec::new(),
                capability: None,
            },
        }
    }

    fn tag(task: Microtask) -> Value {
        let MicrotaskKind::Call { callee, .. } = task.kind else {
            panic!("expected callback")
        };
        callee
    }

    #[test]
    fn enqueue_then_drain_preserves_order() {
        let mut q = MicrotaskQueue::new();
        q.enqueue(task_for(1));
        q.enqueue(task_for(2));
        q.enqueue(task_for(3));
        let batch_len = q.begin_drain().unwrap();
        assert_eq!(batch_len, 3);
        let mut order: Vec<i32> = Vec::new();
        while let Some(task) = q.next_in_flight() {
            order.push(tag(task).as_number().unwrap().as_smi().unwrap());
        }
        assert_eq!(order, vec![1, 2, 3]);
        q.end_drain();
        assert!(!q.has_pending_sync());
    }

    #[test]
    fn end_drain_returns_unexecuted_tasks_to_pending_in_order() {
        let mut q = MicrotaskQueue::new();
        q.enqueue(task_for(1));
        q.enqueue(task_for(2));
        q.enqueue(task_for(3));
        let _ = q.begin_drain().unwrap();
        // Driver executes task 1, then aborts the drain (error path).
        let first = q.next_in_flight().unwrap();
        assert_eq!(tag(first).as_number().unwrap().as_smi().unwrap(), 1);
        q.end_drain();
        // Tasks 2 and 3 must survive, in order, for the next drain.
        let next_len = q.begin_drain().unwrap();
        assert_eq!(next_len, 2);
        let mut order: Vec<i32> = Vec::new();
        while let Some(task) = q.next_in_flight() {
            order.push(tag(task).as_number().unwrap().as_smi().unwrap());
        }
        assert_eq!(order, vec![2, 3]);
        q.end_drain();
    }

    #[test]
    fn interrupted_step_preserves_the_prefix_and_new_arrivals() {
        let mut q = MicrotaskQueue::new();
        q.enqueue(task_for(1));
        q.enqueue(task_for(2));
        assert!(q.begin_step());
        q.enqueue(task_for(3));
        assert!(q.has_pending_sync());
        q.end_drain();
        assert!(q.begin_step());
        assert_eq!(tag(q.next_in_flight().unwrap()), Value::number_i32(1));
        assert!(q.next_in_flight().is_none());
        assert!(!q.begin_step());
        assert_eq!(q.next_generation(), 2);
        assert!(!q.has_pending_sync());
        assert_eq!(tag(q.next_in_flight().unwrap()), Value::number_i32(2));
        assert_eq!(tag(q.next_in_flight().unwrap()), Value::number_i32(3));
        q.end_drain();
        assert!(!q.has_any_pending());
    }

    #[test]
    fn nested_begin_drain_returns_none() {
        let mut q = MicrotaskQueue::new();
        q.enqueue(task_for(1));
        let _outer = q.begin_drain().unwrap();
        // Reentrant drain: returns None until end_drain is called.
        assert!(q.begin_drain().is_none());
        q.end_drain();
    }

    #[test]
    fn enqueue_during_drain_lands_in_next_batch() {
        let mut q = MicrotaskQueue::new();
        q.enqueue(task_for(1));
        let batch_len = q.begin_drain().unwrap();
        assert_eq!(batch_len, 1);
        // Simulate the driver running a task that pushes another.
        let _ = q.next_in_flight().unwrap();
        q.enqueue(task_for(2));
        // The fresh push lands on the next generation.
        q.end_drain();
        let next_len = q.begin_drain().unwrap();
        assert_eq!(next_len, 1);
        let next = q.next_in_flight().unwrap();
        assert_eq!(tag(next).as_number().unwrap().as_smi().unwrap(), 2);
        q.end_drain();
    }

    #[test]
    fn generation_increments_per_admission() {
        let mut q = MicrotaskQueue::new();
        assert_eq!(q.generation(), 0);
        q.enqueue(task_for(1));
        let _ = q.begin_drain().unwrap();
        assert_eq!(q.generation(), 1);
        q.end_drain();
        let _ = q.begin_drain().unwrap();
        assert_eq!(q.generation(), 2);
        q.end_drain();
    }

    #[test]
    fn large_buffer_is_released_only_after_all_generations_finish() {
        let mut q = MicrotaskQueue::new();
        let burst = MicrotaskQueue::RETAINED_JOBS + 1;
        for _ in 0..burst {
            q.enqueue(task_for(1));
        }
        assert_eq!(q.begin_drain(), Some(burst));
        assert!(q.next_in_flight().is_some());
        q.enqueue(task_for(2));
        q.end_drain();
        assert_eq!(q.checkpoint_jobs().unwrap().len(), burst);
        assert_eq!(q.begin_drain(), Some(burst));
        for _ in 1..burst {
            assert_eq!(tag(q.next_in_flight().unwrap()), Value::number_i32(1));
        }
        assert_eq!(tag(q.next_in_flight().unwrap()), Value::number_i32(2));
        assert!(q.checkpoint_jobs().is_none());
        q.end_drain();
        assert_eq!(q.checkpoint_jobs().unwrap().capacity(), 0);
        q.enqueue(task_for(3));
        assert!(q.begin_step());
        assert_eq!(tag(q.next_in_flight().unwrap()), Value::number_i32(3));
        q.end_drain();
        assert!(q.checkpoint_jobs().unwrap().capacity() > 0);
    }

    #[test]
    fn microtask_records_stay_isolate_local() {
        static_assertions::assert_not_impl_any!(Microtask: Send, Sync);
    }
}
