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
//! - [`Microtask`] — task record (callee + this + inline args).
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

/// One queued microtask.
///
/// Args use a 4-element inline `SmallVec` so the typical
/// `Promise.resolve().then(fn)` (1 arg) and `queueMicrotask(fn)`
/// (0 args) shapes never allocate.
///
/// The default [`MicrotaskKind::Call`] dispatch invokes `callee`
/// with `args`. The [`MicrotaskKind::AsyncResume`] kind is the
/// async-await suspension point's settlement vehicle: when the
/// awaited promise settles, the runtime parks the suspended frame
/// onto a fresh microtask. The drain restores that activation
/// at the successor of `Op::Await` or delivers a rejection there.
#[derive(Debug)]
pub struct Microtask {
    /// Function value to invoke. Must satisfy `is_callable` for
    /// [`MicrotaskKind::Call`] tasks; ignored entirely for the
    /// async-resume kind.
    pub callee: Value,
    /// `this` binding for the call. Spec microtasks have
    /// `undefined`; embedder-injected callbacks may bind otherwise.
    pub this_value: Value,
    /// Arguments. 0–4 inline; 5+ heap. For
    /// [`MicrotaskKind::AsyncResume`] the slot at index 0 carries
    /// the resolved value (fulfilment) or rejection reason.
    pub args: SmallVec<[Value; 4]>,
    /// Admitted source context. A native-only job may carry `None`; bytecode
    /// dispatch resolves its exact callable FunctionID through CodeSpace.
    /// Parked frames retain their own source context.
    pub context: Option<ExecutionContext>,
    /// Job realm selected at admission, independent of the callable source
    /// chunk and the realm active when the queue is drained.
    pub realm_id: u32,
    /// Optional `{resolve, reject}` capability to settle with the
    /// task's outcome. Promise reaction jobs use this so the
    /// handler's return value flows into the next promise in the
    /// chain (and a thrown error rejects it). `None` for plain
    /// `queueMicrotask(fn)` callbacks.
    pub result_capability: Option<crate::PromiseCapability>,
    /// What flavour of work this task represents. Defaults to
    /// [`MicrotaskKind::Call`] (the `queueMicrotask(fn, args...)`
    /// shape). `Op::Await` enqueues [`MicrotaskKind::AsyncResume`]
    /// to wake a parked async frame.
    pub kind: MicrotaskKind,
    /// Async context captured when this task was queued. The drain restores it
    /// around the task, so a store entered before an `await` is still current
    /// when the continuation runs.
    pub async_context: Value,
}

/// What a queued microtask actually does when the drain reaches
/// it. The default `Call` is `queueMicrotask(callee, args...)` — a
/// plain top-level invocation with optional reaction-mode
/// settlement. `AsyncResume` is the await-suspension settlement
/// vehicle: instead of calling `callee`, the drain re-pushes the
/// parked frame, writes the resolution value into the await's
/// destination register (or throws into the frame on rejection),
/// and runs the activation until it suspends or settles its promise.
#[derive(Debug)]
#[non_exhaustive]
pub enum MicrotaskKind {
    /// `queueMicrotask(callee, args...)`. Default for both plain
    /// `queueMicrotask` calls and promise-reaction handlers.
    Call,
    /// A reaction without a handler on a bare capability: settle the
    /// capability's promise with `args[0]` as fulfillment (`true`) or
    /// rejection reason.
    PassThrough {
        /// Which side of the reaction ran.
        fulfilled: bool,
    },
    /// §27.2.2.2 PromiseResolveThenableJob: `callee` is `then`,
    /// `this_value` the thenable and `args[0]` the promise to resolve. The
    /// resolving functions are created only when `then` is not the
    /// built-in one on a pristine promise.
    ResolveThenable,
    /// Host cleanup callback queued after a `FinalizationRegistry`
    /// cell's target was found dead by GC. Dispatch is identical to
    /// [`Self::Call`], but the distinct kind keeps finalization jobs
    /// visible to tests and future host scheduling policy.
    FinalizationCallback,
    /// Resume a parked async frame. `frame` was popped off the
    /// active stack at the matching `Op::Await`; the drain rebuilds
    /// a fresh stack containing only this frame and continues
    /// execution from the next pc.
    AsyncResume {
        /// Owned parked state consumed to create the active frame. Boxed so the
        /// `Microtask` stays small in the common-case `Call` enqueue path.
        frame: Box<crate::frame_state::ParkedFrameState>,
        /// Detached cold record extracted from the interpreter pool
        /// at suspend time. The drain re-attaches it before pushing
        /// the frame back onto the stack. `None` when the parked
        /// frame had no cold state.
        cold: Option<Box<crate::cold_frame::ColdFrame>>,
        /// Register inside `frame` that receives the awaited
        /// value on the fulfilled path.
        await_dst: u16,
        /// `true` when the awaited promise fulfilled. `false`
        /// rejects: the resume path immediately unwinds with
        /// `args[0]` as the thrown value.
        fulfilled: bool,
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
        for value in [&self.callee, &self.this_value, &self.async_context] {
            crate::code_liveness::visit_value(value, visitor);
        }
        for value in &self.args {
            crate::code_liveness::visit_value(value, visitor);
        }
        if let Some(capability) = &self.result_capability {
            crate::code_liveness::visit_value(&capability.promise, visitor);
            crate::code_liveness::visit_value(&capability.resolve, visitor);
            crate::code_liveness::visit_value(&capability.reject, visitor);
        }
        match &self.kind {
            MicrotaskKind::Call
            | MicrotaskKind::FinalizationCallback
            | MicrotaskKind::PassThrough { .. }
            | MicrotaskKind::ResolveThenable => {}
            MicrotaskKind::AsyncResume { frame, cold, .. } => {
                frame.visit_function_ids(visitor);
                if let Some(cold) = cold {
                    cold.visit_function_ids(visitor);
                }
            }
        }
    }

    /// Trace every GC-bearing value slot held by this queued task.
    pub(crate) fn trace_roots(&mut self, visitor: &mut otter_gc::RootTrace<'_>) {
        visitor.value(&mut self.callee);
        visitor.value(&mut self.this_value);
        visitor.value(&mut self.async_context);
        for arg in &mut self.args {
            visitor.value(arg);
        }
        if let Some(capability) = &mut self.result_capability {
            visitor.value(&mut capability.promise);
            visitor.value(&mut capability.resolve);
            visitor.value(&mut capability.reject);
        }
        match &mut self.kind {
            MicrotaskKind::Call
            | MicrotaskKind::FinalizationCallback
            | MicrotaskKind::PassThrough { .. }
            | MicrotaskKind::ResolveThenable => {}
            MicrotaskKind::AsyncResume { frame, cold, .. } => {
                frame.trace_slots(visitor);
                if let Some(c) = cold {
                    c.trace_cold_slots(visitor);
                }
            }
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
            callee: Value::number_i32(n),
            this_value: Value::undefined(),
            args: SmallVec::new(),
            context: None,
            realm_id: 0,
            result_capability: None,
            async_context: Value::undefined(),
            kind: MicrotaskKind::Call,
        }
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
            order.push(task.callee.as_number().unwrap().as_smi().unwrap());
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
        assert_eq!(first.callee.as_number().unwrap().as_smi().unwrap(), 1);
        q.end_drain();
        // Tasks 2 and 3 must survive, in order, for the next drain.
        let next_len = q.begin_drain().unwrap();
        assert_eq!(next_len, 2);
        let mut order: Vec<i32> = Vec::new();
        while let Some(task) = q.next_in_flight() {
            order.push(task.callee.as_number().unwrap().as_smi().unwrap());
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
        assert_eq!(q.next_in_flight().unwrap().callee, Value::number_i32(1));
        assert!(q.next_in_flight().is_none());
        assert!(!q.begin_step());
        assert_eq!(q.next_generation(), 2);
        assert!(!q.has_pending_sync());
        assert_eq!(q.next_in_flight().unwrap().callee, Value::number_i32(2));
        assert_eq!(q.next_in_flight().unwrap().callee, Value::number_i32(3));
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
        assert_eq!(next.callee.as_number().unwrap().as_smi().unwrap(), 2);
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
            assert_eq!(q.next_in_flight().unwrap().callee, Value::number_i32(1));
        }
        assert_eq!(q.next_in_flight().unwrap().callee, Value::number_i32(2));
        assert!(q.checkpoint_jobs().is_none());
        q.end_drain();
        assert_eq!(q.checkpoint_jobs().unwrap().capacity(), 0);
        q.enqueue(task_for(3));
        assert!(q.begin_step());
        assert_eq!(q.next_in_flight().unwrap().callee, Value::number_i32(3));
        q.end_drain();
        assert!(q.checkpoint_jobs().unwrap().capacity() > 0);
    }

    #[test]
    fn microtask_records_stay_isolate_local() {
        static_assertions::assert_not_impl_any!(Microtask: Send, Sync);
    }
}
