//! Helper threads one heap runs collection work on.
//!
//! # Contents
//! - [`GcThreads`] — the heap's helper threads and [`GcThreads::run`], which
//!   runs one job on the calling thread and on every helper that joins it
//!   while it is open, or [`GcThreads::start_background`] /
//!   [`GcThreads::join_background`], which run one job on the helpers alone
//!   while the calling thread continues.
//! - [`WorkPool`] — chunks of work the workers of one job hand each other,
//!   and the termination test of a job that ends when every worker that
//!   joined it runs dry.
//!
//! # Invariants
//! - The threads belong to one heap: they start at its first parallel job and
//!   are stopped and joined when it drops. No state is shared between heaps.
//! - Participation is dynamic. A helper runs a job only if it joins while the
//!   job is open; the posting thread closes it when its own part returns and
//!   then waits only for the helpers that joined. A helper that wakes after
//!   the close skips the job without touching its context, so a pause never
//!   waits for a thread the scheduler has not run yet, and a job's work must
//!   be complete with any number of helpers, none included.
//! - Helpers receive only owned callbacks. The collector may borrow local
//!   state in its own callback. Join releases all worker references before
//!   the collector reclaims job state.
//! - A panic on any thread inside a job aborts the process: the heap is
//!   partially collected and cannot be resumed or unwound safely.
//! - [`WorkPool::take`] reports the end of a job only when every worker that
//!   joined the pool is waiting in it with nothing shared and no other source
//!   of work left, so no worker can still produce a chunk; a worker joining
//!   after that finds the job ended.
//!
//! # See also
//! - [`crate::scavenger`] — the parallel copying collection that uses them.

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// Stack reserved for each helper: collection work is iterative.
const HELPER_STACK_BYTES: usize = 512 * 1024;

/// Most helpers a heap starts; the collecting thread is one more worker.
const MAX_HELPERS: usize = 3;

#[derive(Default)]
struct State {
    /// Incremented once per job.
    generation: u64,
    job: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Helpers that joined the current job and have not finished it.
    active: usize,
    stopping: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    start: Condvar,
    done: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The heap's collection helper threads.
#[derive(Default)]
pub struct GcThreads {
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
    started: bool,
    /// A background job runs on the helpers.
    background: bool,
}

impl GcThreads {
    /// Workers a job runs on: the helpers plus the calling thread. Starts the
    /// helpers on first use.
    pub(crate) fn workers(&mut self) -> usize {
        if !self.started {
            self.started = true;
            let helpers = std::thread::available_parallelism()
                .map_or(0, |cores| cores.get().saturating_sub(1))
                .min(MAX_HELPERS);
            for index in 1..=helpers {
                let shared = Arc::clone(&self.shared);
                if let Ok(thread) = std::thread::Builder::new()
                    .name(format!("otter-gc-{index}"))
                    .stack_size(HELPER_STACK_BYTES)
                    .spawn(move || help(&shared))
                {
                    self.threads.push(thread);
                }
            }
        }
        self.threads.len() + 1
    }

    /// Only the caller may borrow local state. A late helper can skip the job.
    pub(crate) fn run(&mut self, main: impl FnOnce(), helper: impl Fn() + Send + Sync + 'static) {
        abort_on_panic(|| {
            self.start_background(helper);
            main();
            self.join_background();
        });
    }

    /// Publish an owned callback until join. Helpers may join late or skip
    /// the job entirely. The caller arranges for each invocation to terminate.
    pub(crate) fn start_background(&mut self, work: impl Fn() + Send + Sync + 'static) -> usize {
        assert!(!self.background, "one background job at a time");
        let helpers = self.workers() - 1;
        if helpers != 0 {
            self.post(Arc::new(work));
            self.background = true;
        }
        helpers
    }

    /// Close the background job and wait until every helper that joined it
    /// returned.
    pub(crate) fn join_background(&mut self) {
        if std::mem::take(&mut self.background) {
            self.close_and_wait();
        }
    }

    fn post(&self, job: Arc<dyn Fn() + Send + Sync>) {
        let mut state = self.shared.lock();
        state.generation += 1;
        state.job = Some(job);
        drop(state);
        self.shared.start.notify_all();
    }

    fn close_and_wait(&self) {
        let mut state = self.shared.lock();
        let job = state.job.take();
        while state.active != 0 {
            state = self
                .shared
                .done
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(state);
        drop(job);
    }
}

impl Drop for GcThreads {
    fn drop(&mut self) {
        self.shared.lock().stopping = true;
        self.shared.start.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// One helper: run each new job once until the heap stops.
fn help(shared: &Shared) {
    let mut seen = 0;
    loop {
        let job = {
            let mut state = shared.lock();
            loop {
                if state.stopping {
                    return;
                }
                if state.generation != seen {
                    // A closed job is over for this helper: its context may
                    // already be gone.
                    seen = state.generation;
                    if let Some(job) = state.job.clone() {
                        state.active += 1;
                        break job;
                    }
                }
                state = shared
                    .start
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        abort_on_panic(|| job());
        drop(job);
        let mut state = shared.lock();
        state.active -= 1;
        if state.active == 0 {
            shared.done.notify_all();
        }
    }
}

/// A partially evacuated heap must never return to the mutator.
pub(crate) fn abort_on_panic<R>(work: impl FnOnce() -> R) -> R {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| std::process::abort())
}

/// Chunks of work the workers of one parallel job hand each other.
pub(crate) struct WorkPool<T> {
    state: Mutex<PoolState<T>>,
    wake: Condvar,
    /// Workers waiting in [`Self::take`]; read without the lock as a hint.
    idle: AtomicUsize,
}

struct PoolState<T> {
    chunks: Vec<Vec<T>>,
    idle: usize,
    /// Workers that joined: the collecting thread and every helper that
    /// called [`WorkPool::join`].
    workers: usize,
    done: bool,
}

impl<T> WorkPool<T> {
    /// A pool the collecting thread works on; helpers [`Self::join`] it.
    pub(crate) fn new() -> Self {
        Self::with_chunks(Vec::new())
    }

    /// Adopt pending batches before workers start, without per-batch locks.
    pub(crate) fn with_chunks(chunks: Vec<Vec<T>>) -> Self {
        Self {
            state: Mutex::new(PoolState {
                chunks,
                idle: 0,
                workers: 1,
                done: false,
            }),
            wake: Condvar::new(),
            idle: AtomicUsize::new(0),
        }
    }

    /// Count a helper as a worker of this pool before it takes or shares
    /// anything. After the job ended its [`Self::take`] returns `None`.
    pub(crate) fn join(&self) {
        self.lock().workers += 1;
    }

    fn lock(&self) -> MutexGuard<'_, PoolState<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether some worker waits for work.
    #[inline]
    pub(crate) fn has_idle(&self) -> bool {
        self.idle.load(Ordering::Relaxed) != 0
    }

    /// Hand `chunk` to a waiting worker.
    pub(crate) fn share(&self, chunk: Vec<T>) {
        self.lock().chunks.push(chunk);
        self.wake.notify_one();
    }

    /// Take a shared chunk, waiting while another worker may still share
    /// one. `None` once every joined worker waits here with nothing shared
    /// and `exhausted` reports no other source of work.
    pub(crate) fn take(&self, exhausted: impl Fn() -> bool) -> Option<Vec<T>> {
        let mut state = self.lock();
        loop {
            if let Some(chunk) = state.chunks.pop() {
                return Some(chunk);
            }
            if state.done {
                return None;
            }
            if state.idle + 1 == state.workers && exhausted() {
                state.done = true;
                self.wake.notify_all();
                return None;
            }
            state.idle += 1;
            self.idle.store(state.idle, Ordering::Relaxed);
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            state.idle -= 1;
            self.idle.store(state.idle, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_releases_background_captures_before_reuse() {
        let mut threads = GcThreads::default();
        for _ in 0..32 {
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&calls);
            let helpers = threads.start_background(move || {
                counter.fetch_add(1, Ordering::Relaxed);
            });
            threads.join_background();
            let calls = Arc::try_unwrap(calls).expect("job released at join");
            assert!(calls.into_inner() <= helpers);
        }
    }

    #[test]
    fn scoped_jobs_keep_private_state_on_the_collector() {
        let mut threads = GcThreads::default();
        let workers = threads.workers();
        let mut private = Vec::new();
        for generation in 0..64 {
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&calls);
            threads.run(
                || {
                    private.push(std::cell::Cell::new(generation));
                    calls.fetch_add(1, Ordering::Relaxed);
                },
                move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                },
            );
            let calls = Arc::try_unwrap(calls).expect("no helper retains a completed job");
            assert!((1..=workers).contains(&calls.into_inner()));
        }
        assert_eq!(private.last().unwrap().get(), 63);
    }
}
