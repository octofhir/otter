//! Tri-color marking of the old generation: the stop-the-world drain and the
//! concurrent marker that runs on the heap's helper threads beside the
//! mutator.
//!
//! # Algorithm
//!
//! 1. Roots → shade each old target gray and enqueue it.
//! 2. Drain: claim a gray cell black, trace its slots, shade each white old
//!    child gray and enqueue it. Repeat until empty.
//! 3. After the drain every reachable old object is black; whatever is still
//!    white is garbage.
//!
//! Only old and large cells are marked. Young cells never enter a worklist:
//! the collection that finishes a cycle scavenges first and then visits
//! every surviving young cell as a root of the old generation.
//!
//! A concurrent cycle runs the drain on the helper threads while the mutator
//! runs. The insertion barrier shades every old white child the mutator
//! stores; old cells allocated during the cycle are born black. A visit
//! claims its cell black before reading it, so a store no barrier saw finds
//! it black and re-grays it for the final pause. A body type that did not opt
//! in to concurrent visits ([`crate::SafeTraceable::CONCURRENT_MARKING`]) is set
//! aside, still gray, for the final pause, which also re-scans the roots and
//! drains everything left.
//!
//! # Contents
//!
//! - [`MarkingState`] — the mutator's worklist, the `is_marking` flag the
//!   barrier checks, the stop-the-world drains and the concurrent cycle.
//!
//! # Invariants
//!
//! - `is_marking == true` only between [`MarkingState::start_cycle`] and
//!   [`MarkingState::finish_cycle`]; the insertion barrier is live then.
//! - Worklists hold compressed offsets of gray old or large cells. Shading is a
//!   compare-and-swap from white to gray, so exactly one thread enqueues and
//!   traces each object.
//! - Concurrent visits receive compressed offsets from snapshots and never
//!   write a body or read a tagged slot twice. A layout-locked type takes its
//!   cell's layout lock.
//! - Helpers run the concurrent drain only between
//!   [`MarkingState::start_concurrent`] and [`MarkingState::stop_concurrent`];
//!   no other job uses the helpers in between, and the mutator stops them
//!   before any collection. Once stop is set under the pool lock, helpers
//!   only return chunks. Deferred cells can then share the same pool.
//! - Each traced object's size is added to its page's live bytes atomically;
//!   the cycle's total is merged once a drain ends.
//!
//! # See also
//!
//! - [`crate::barrier`] — the insertion half of the write barrier.
//! - [`crate::heap::GcHeap`] — when cycles start and how they finish.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::compressed::RawGc;
use crate::gc_threads::{GcThreads, WorkPool};
use crate::header::MarkColor;
use crate::trace::{ConcurrentTraceFn, TraceTable};
use crate::trace::{TraceBody, TraceCage};

/// Worklist length past which a marking thread hands half to idle threads.
const SHARE_THRESHOLD: usize = 128;
/// Mutator worklist length at which the barrier publishes it to the
/// concurrent marker.
const PUBLISH_THRESHOLD: usize = 512;
/// Objects a concurrent marker visits between two looks at its stop flag.
const STOP_POLL: usize = 256;

/// Worklist + book-keeping for a marking cycle.
pub struct MarkingState {
    worklist: Vec<RawGc>,
    /// Bytes covered by black objects discovered so far this
    /// cycle. The sweeper consults this for live-set accounting.
    pub live_bytes: usize,
    /// `true` while a marking cycle is active: the insertion barrier shades.
    is_marking: bool,
    /// The concurrent drain, while helpers run it.
    concurrent: Option<Arc<Concurrent>>,
    /// Old cells the final pause visits: black ones the mutator changed
    /// without a barrier, and those born during the cycle whose type the
    /// concurrent marker does not visit.
    final_visits: Vec<RawGc>,
    /// The mutator runs inside an active cycle: it is neither in the pause
    /// that started it nor in the one finishing it.
    mutator_phase: bool,
}

impl Default for MarkingState {
    fn default() -> Self {
        Self::new()
    }
}

impl MarkingState {
    /// Empty state.
    pub fn new() -> Self {
        Self {
            worklist: Vec::new(),
            live_bytes: 0,
            is_marking: false,
            concurrent: None,
            final_visits: Vec::new(),
            mutator_phase: false,
        }
    }

    /// Whether the mutator runs inside an active marking cycle.
    #[inline]
    #[must_use]
    pub fn mutator_phase(&self) -> bool {
        self.mutator_phase
    }

    /// Mark the mutator's part of the cycle begun or ended.
    pub(crate) fn set_mutator_phase(&mut self, running: bool) {
        self.mutator_phase = running;
    }

    /// After the mutator changed a body without a barrier: a black
    /// old cell is re-grayed for the final pause to visit again.
    #[inline]
    pub(crate) fn regray_changed(&mut self, body: &TraceBody<'_>) {
        // Pairs with the fence after a concurrent visit claims a header.
        std::sync::atomic::fence(Ordering::SeqCst);
        if !body.header().is_young() && body.header().try_regray() {
            self.final_visits.push(body.raw());
        }
    }

    /// Settle the color of an old cell just born while a cycle is active:
    /// black, counted live now, since no visit follows. Its allocator then
    /// barriers every edge it was initialized with, and later stores pass
    /// the barrier or re-gray it.
    #[inline]
    pub(crate) fn record_old_birth(&mut self, body: &TraceBody<'_>) {
        debug_assert!(self.is_marking && !body.header().is_young());
        body.header().set_mark_color(MarkColor::Black);
        self.live_bytes += body.account_live();
    }

    /// Move the cells queued for the final pause onto the worklist.
    pub(crate) fn take_final_visits(&mut self) {
        if self.final_visits.capacity() > self.worklist.capacity() {
            std::mem::swap(&mut self.worklist, &mut self.final_visits);
        }
        self.worklist.reserve_exact(self.final_visits.len());
        self.worklist.append(&mut self.final_visits);
    }

    /// True while a marking cycle is in progress.
    #[inline]
    pub fn is_marking(&self) -> bool {
        self.is_marking
    }

    /// Address of the marking flag byte.
    ///
    /// Compiled code tests the insertion barrier's precondition inline, so it
    /// needs the one byte rather than the state that owns it. The address is
    /// stable for the heap's lifetime.
    #[must_use]
    pub fn marking_flag_addr(&self) -> *const u8 {
        std::ptr::from_ref(&self.is_marking).cast::<u8>()
    }

    /// Shade a white old target and publish a full chunk to waiting helpers.
    ///
    /// # Safety
    /// The target is null or a live cell of this heap.
    #[inline]
    pub(crate) unsafe fn shade_target(&mut self, target: RawGc) {
        // SAFETY: roots and mutator stores name initialized cells.
        if unsafe { TraceCage::current().shade(target, false) } {
            self.worklist.push(target);
            if self.worklist.len() >= PUBLISH_THRESHOLD {
                self.publish();
            }
        }
    }

    /// Merge only joined scavenger batches. Reuse the worker allocation
    /// when the marker has no pending work and its buffer is too small.
    pub(crate) fn accept_promotions(&mut self, batch: crate::scavenger::GrayPromotions) {
        debug_assert!(self.is_marking && !self.is_concurrent());
        let offsets = batch.into_offsets();
        if self.worklist.is_empty() && self.worklist.capacity() < offsets.len() {
            self.worklist = offsets;
        } else {
            self.worklist.extend(offsets);
        }
    }

    /// Begin a marking cycle.
    pub fn start_cycle(&mut self) {
        debug_assert!(!self.is_marking);
        self.is_marking = true;
        self.live_bytes = 0;
        debug_assert!(self.worklist.is_empty());
    }

    /// End the marking cycle.
    pub fn finish_cycle(&mut self) {
        debug_assert!(self.concurrent.is_none());
        self.is_marking = false;
        self.mutator_phase = false;
        debug_assert!(self.worklist.is_empty() && self.final_visits.is_empty());
        // Retain a single warm worklist, never a second high-water mark.
        self.final_visits = Vec::new();
    }

    /// Drain the worklist completely under the supplied trace
    /// table. Used by the STW old-gen mark phase.
    ///
    /// # Safety
    ///
    /// The mutator is stopped and no concurrent drain runs; every header on
    /// the worklist is alive.
    pub unsafe fn drain_full(&mut self, trace_table: &TraceTable) {
        let cage = TraceCage::current();
        // SAFETY: caller-side invariant from STW pause.
        unsafe {
            while let Some(header) = self.worklist.pop() {
                self.live_bytes += mark_one(cage, header, trace_table, &mut self.worklist);
            }
        }
    }

    /// Drain at most `budget` headers and return how many were
    /// processed.
    ///
    /// # Safety
    ///
    /// Same as [`Self::drain_full`].
    pub unsafe fn drain_with_budget(&mut self, budget: usize, trace_table: &TraceTable) -> usize {
        let cage = TraceCage::current();
        let mut done = 0;
        // SAFETY: see drain_full.
        unsafe {
            while done < budget {
                let Some(header) = self.worklist.pop() else {
                    break;
                };
                self.live_bytes += mark_one(cage, header, trace_table, &mut self.worklist);
                done += 1;
            }
        }
        done
    }

    /// Drain the worklist completely on the heap's helper threads and the
    /// calling thread. Used by stop-the-world mark phases on large heaps.
    ///
    /// # Safety
    ///
    /// Same as [`Self::drain_full`]; the trace table's callbacks must be
    /// object-local.
    pub unsafe fn drain_parallel(
        &mut self,
        trace_table: &Arc<TraceTable>,
        threads: &mut GcThreads,
    ) {
        let workers = threads.workers();
        if workers <= 1 {
            // SAFETY: forwarded from the caller.
            unsafe { self.drain_full(trace_table) };
            return;
        }
        let job = Arc::new(ParallelMark {
            trace_table: Arc::clone(trace_table),
            pool: WorkPool::new(),
            live_bytes: AtomicUsize::new(0),
        });
        let helper = Arc::clone(&job);
        threads.run(
            // SAFETY: STW; only the collector borrows the original gray list.
            || unsafe { mark_worker(&job, &mut self.worklist) },
            move || {
                helper.pool.join();
                // SAFETY: STW; helpers take gray headers from the pool
                // and atomic shading prevents duplicate visits.
                unsafe { mark_worker(&helper, &mut Vec::new()) };
            },
        );
        self.live_bytes += job.live_bytes.load(Ordering::Relaxed);
    }

    /// Number of gray headers waiting on the mutator's worklist.
    pub fn pending(&self) -> usize {
        self.worklist.len()
    }

    /// Whether helpers are running the concurrent drain.
    #[must_use]
    pub fn is_concurrent(&self) -> bool {
        self.concurrent.is_some()
    }

    /// Start the concurrent drain of the current worklist on the helpers;
    /// `false` when there are none, and the caller then drains it in a pause.
    ///
    /// # Safety
    ///
    /// A marking cycle is active, the worklist holds gray old headers, and
    /// the caller stops the drain with [`Self::stop_concurrent`] before any
    /// collection, heap walk or drop of the heap.
    pub unsafe fn start_concurrent(
        &mut self,
        trace_table: &TraceTable,
        threads: &mut GcThreads,
    ) -> bool {
        debug_assert!(self.is_marking && self.concurrent.is_none());
        let concurrent = Arc::new(Concurrent {
            entries: trace_table.concurrent_entries(),
            pool: Mutex::new(Vec::new()),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            idle: AtomicUsize::new(0),
            helpers: AtomicUsize::new(0),
            live_bytes: AtomicUsize::new(0),
        });
        let job = Arc::clone(&concurrent);
        let helpers = threads.start_background(move || concurrent_worker(&job));
        if helpers == 0 {
            return false;
        }
        concurrent.helpers.store(helpers, Ordering::Relaxed);
        self.concurrent = Some(concurrent);
        self.publish();
        true
    }

    /// Hand the mutator's worklist to the concurrent drain.
    pub fn publish(&mut self) {
        let Some(concurrent) = &self.concurrent else {
            return;
        };
        if self.worklist.is_empty() {
            return;
        }
        let chunk = std::mem::take(&mut self.worklist);
        concurrent.lock_pool().push(chunk);
        concurrent.wake.notify_one();
    }

    /// Whether the concurrent drain ran out of work: every helper waits, and
    /// neither the shared pool nor the mutator's worklist holds anything.
    #[must_use]
    pub fn concurrent_done(&self) -> bool {
        self.concurrent.as_ref().is_some_and(|concurrent| {
            let pool = concurrent.lock_pool();
            self.worklist.is_empty()
                && concurrent.idle.load(Ordering::Acquire)
                    == concurrent.helpers.load(Ordering::Relaxed)
                && pool.is_empty()
        })
    }

    /// Stop the concurrent drain and take back whatever it did not finish,
    /// the bodies it set aside included, onto the worklist.
    pub fn stop_concurrent(&mut self, threads: &mut GcThreads) {
        let Some(concurrent) = self.concurrent.take() else {
            return;
        };
        // Serialize stop with the check before wait, so a helper cannot
        // miss the last notification. Release the pool before joining.
        {
            let _pool = concurrent.lock_pool();
            concurrent.stop.store(true, Ordering::Release);
        }
        concurrent.wake.notify_all();
        threads.join_background();
        // Reuse the largest allocation. Reserve once for the remaining
        // offsets instead of growing a second full-sized queue in stages.
        let mut pool = concurrent.lock_pool();
        if let Some(largest) = pool.iter_mut().max_by_key(|chunk| chunk.capacity())
            && largest.capacity() > self.worklist.capacity()
        {
            std::mem::swap(&mut self.worklist, largest);
        }
        self.worklist.reserve_exact(pool.iter().map(Vec::len).sum());
        for mut chunk in pool.drain(..) {
            self.worklist.append(&mut chunk);
        }
        self.live_bytes += concurrent.live_bytes.load(Ordering::Relaxed);
    }
}

impl Drop for MarkingState {
    fn drop(&mut self) {
        debug_assert!(
            self.concurrent.is_none(),
            "the heap stops its concurrent marker before dropping"
        );
    }
}

/// One concurrent drain, shared by the helpers running it and the mutator.
struct Concurrent {
    /// The registered snapshot readers at the start of the drain.
    entries: [Option<ConcurrentTraceFn>; 256],
    /// Chunks of gray headers waiting for a helper.
    pool: Mutex<Vec<Vec<RawGc>>>,
    wake: Condvar,
    stop: AtomicBool,
    /// Helpers waiting for work.
    idle: AtomicUsize,
    helpers: AtomicUsize,
    live_bytes: AtomicUsize,
}

impl Concurrent {
    fn lock_pool(&self) -> MutexGuard<'_, Vec<Vec<RawGc>>> {
        self.pool.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

/// One helper of a concurrent drain: visit gray headers until stopped,
/// waiting for the mutator to publish more while there are none.
fn concurrent_worker(job: &Concurrent) {
    let mut local: Vec<RawGc> = Vec::new();
    let mut set_aside: Vec<RawGc> = Vec::new();
    let cage = TraceCage::current();
    let mut live = 0usize;
    'drain: loop {
        let mut visited = 0usize;
        while let Some(header) = local.pop() {
            // SAFETY: entries are gray headers of live old objects.
            live += unsafe { visit_concurrent(cage, header, job, &mut local, &mut set_aside) };
            if local.len() > SHARE_THRESHOLD && job.idle.load(Ordering::Relaxed) != 0 {
                let half = local.len() / 2;
                job.lock_pool().push(local.split_off(half));
                job.wake.notify_one();
            }
            visited += 1;
            if visited.is_multiple_of(STOP_POLL) && job.stopping() {
                break 'drain;
            }
        }
        // A helper can sleep for the rest of the cycle. Release the
        // drained chunk before parking. The next claim brings its own.
        local = Vec::new();
        let mut pool = job.lock_pool();
        loop {
            if job.stopping() {
                break 'drain;
            }
            if let Some(chunk) = pool.pop() {
                local = chunk;
                break;
            }
            job.idle.fetch_add(1, Ordering::AcqRel);
            pool = job.wake.wait(pool).unwrap_or_else(PoisonError::into_inner);
            job.idle.fetch_sub(1, Ordering::AcqRel);
        }
    }
    // No helper can pop after observing stop under the pool lock.
    // Transfer the buffers themselves, including deferred bodies.
    debug_assert!(job.stopping());
    if !local.is_empty() || !set_aside.is_empty() {
        let mut pool = job.lock_pool();
        if !local.is_empty() {
            pool.push(local);
        }
        if !set_aside.is_empty() {
            pool.push(set_aside);
        }
    }
    job.live_bytes.fetch_add(live, Ordering::Relaxed);
}

/// Visit one gray header concurrently, or set it aside for the final pause
/// when its type did not opt in. Returns the bytes it marked live.
///
/// # Safety
///
/// `raw` names a gray header of a live old object only this thread visits.
unsafe fn visit_concurrent(
    cage: TraceCage,
    raw: RawGc,
    job: &Concurrent,
    local: &mut Vec<RawGc>,
    set_aside: &mut Vec<RawGc>,
) -> usize {
    // SAFETY: per docstring.
    unsafe {
        let body = cage.resolve(&raw);
        let h = body.header();
        let Some(trace) = job.entries[usize::from(h.type_tag())] else {
            set_aside.push(raw);
            return 0;
        };
        let Some(first) = h.try_begin_visit() else {
            return 0;
        };
        // Pairs with the fence of a mutator change the barrier does not
        // see: either this visit reads the new word, or the mutator finds
        // the header black and re-grays it.
        std::sync::atomic::fence(Ordering::SeqCst);
        let mut visitor = |child| {
            if cage.shade(child, true) {
                local.push(child);
            }
        };
        if !trace(&body, &mut visitor) {
            // Its layout is in flux: wait for the final pause, in the color
            // that pause expects.
            h.set_mark_color(if first {
                MarkColor::Gray
            } else {
                MarkColor::Regray
            });
            set_aside.push(raw);
            return 0;
        }
        if first { body.account_live() } else { 0 }
    }
}

/// One parallel drain.
struct ParallelMark {
    trace_table: Arc<TraceTable>,
    pool: WorkPool<RawGc>,
    live_bytes: AtomicUsize,
}

/// One worker of a parallel drain.
///
/// # Safety
///
/// The mutator is stopped. Local and shared work consists of gray headers
/// of live objects whose trace callbacks are object-local.
unsafe fn mark_worker(job: &ParallelMark, local: &mut Vec<RawGc>) {
    let cage = TraceCage::current();
    let mut live = 0usize;
    loop {
        while let Some(header) = local.pop() {
            // SAFETY: entries are gray headers of live objects.
            live += unsafe { mark_one(cage, header, &job.trace_table, local) };
            if local.len() > SHARE_THRESHOLD && job.pool.has_idle() {
                let half = local.len() / 2;
                job.pool.share(local.split_off(half));
            }
        }
        match job.pool.take(|| true) {
            Some(chunk) => *local = chunk,
            None => break,
        }
    }
    job.live_bytes.fetch_add(live, Ordering::Relaxed);
}

/// Trace one gray header with the mutator stopped, shade its white old
/// children onto `local`, paint it black and return its size.
///
/// # Safety
///
/// `raw` names a gray header of a live object only this thread traces.
unsafe fn mark_one(
    cage: TraceCage,
    raw: RawGc,
    trace_table: &TraceTable,
    local: &mut Vec<RawGc>,
) -> usize {
    // SAFETY: per docstring.
    unsafe {
        let mut body = cage.resolve(&raw);
        let Some(first) = body.header().try_begin_visit() else {
            return 0;
        };
        trace_table.trace(
            &mut body,
            &mut crate::trace::BodyTracer::marking(cage, local),
        );
        if first { body.account_live() } else { 0 }
    }
}
