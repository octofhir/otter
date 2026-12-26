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
//!   [`MarkingPause::start_concurrent`] and [`MarkingState::stop_concurrent`];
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
use crate::heap::MarkingPause;
use crate::trace::{ConcurrentTraceFn, TraceTable};
use crate::trace::{Gray, TraceBody, TraceCage};

/// Worklist length past which a marking thread hands half to idle threads.
const SHARE_THRESHOLD: usize = 128;
/// Mutator worklist length at which the barrier publishes it to the
/// concurrent marker.
const PUBLISH_THRESHOLD: usize = 512;
/// Objects a concurrent marker visits between two looks at its stop flag.
const STOP_POLL: usize = 256;

/// Worklist + book-keeping for a marking cycle.
pub struct MarkingState {
    worklist: Vec<Gray>,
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
    final_visits: Vec<Gray>,
    /// Strong marking is open. Changes require a final visit until the
    /// root scan and the last drain both return successfully.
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

    /// Whether mutator changes still need a final visit.
    #[inline]
    #[must_use]
    pub fn mutator_phase(&self) -> bool {
        self.mutator_phase
    }

    /// Only a completed drain may enable weak processing and sweeping.
    pub(crate) fn complete_strong_mark(&mut self) {
        self.mutator_phase = false;
        self.assert_ready_to_sweep();
    }

    /// After the mutator changed a body without a barrier: a black
    /// old cell is re-grayed for the final pause to visit again.
    #[inline]
    pub(crate) fn regray_changed(&mut self, body: &TraceBody<'_>) {
        // Pairs with the fence after a concurrent visit claims a header.
        std::sync::atomic::fence(Ordering::SeqCst);
        if let Some(gray) = Gray::changed(body) {
            self.final_visits.push(gray);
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
        if let Some(gray) = unsafe { TraceCage::current().shade(target, false) } {
            self.worklist.push(gray);
            if self.worklist.len() >= PUBLISH_THRESHOLD {
                self.publish();
            }
        }
    }

    /// Merge only joined scavenger batches. Reuse the worker allocation
    /// when the marker has no pending work and its buffer is too small.
    pub(crate) fn accept_promotions(&mut self, batch: crate::scavenger::GrayPromotions) {
        debug_assert!(self.is_marking && !self.is_concurrent());
        let offsets = batch.into_entries();
        if self.worklist.is_empty() && self.worklist.capacity() < offsets.len() {
            self.worklist = offsets;
        } else {
            self.worklist.extend(offsets);
        }
    }

    /// Begin a marking cycle.
    pub(crate) fn start_cycle(&mut self) {
        debug_assert!(!self.is_marking);
        self.is_marking = true;
        self.mutator_phase = true;
        self.live_bytes = 0;
        debug_assert!(self.worklist.is_empty());
    }

    /// End the marking cycle.
    pub(crate) fn finish_cycle(&mut self) {
        debug_assert!(self.concurrent.is_none());
        self.is_marking = false;
        self.mutator_phase = false;
        debug_assert!(self.worklist.is_empty() && self.final_visits.is_empty());
        // Retain a single warm worklist, never a second high-water mark.
        self.final_visits = Vec::new();
    }

    /// A split sweep must never retire pages while a helper or a deferred
    /// visit can still refer to them. Check before any weak state is pruned.
    pub(crate) fn assert_ready_to_sweep(&self) {
        assert!(
            self.is_marking
                && !self.mutator_phase
                && self.concurrent.is_none()
                && self.worklist.is_empty()
                && self.final_visits.is_empty(),
            "sweep requires a completed marking cycle"
        );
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

    /// Hand the mutator's worklist to the concurrent drain.
    pub(crate) fn publish(&mut self) {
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
    pub(crate) fn stop_concurrent(&mut self, threads: &mut GcThreads) {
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

impl MarkingPause<'_> {
    /// Resume snapshot tracing. The heap joins these helpers on every
    /// collection and before dropping its pages.
    pub(crate) fn start_concurrent(self) {
        let (marker, table, threads) = self.parts();
        let concurrent = Arc::new(Concurrent {
            entries: table.concurrent_entries(),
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
            return;
        }
        concurrent.helpers.store(helpers, Ordering::Relaxed);
        marker.concurrent = Some(concurrent);
        marker.publish();
    }

    pub(crate) fn drain_with_budget(self, budget: usize) -> usize {
        let (marker, table, _) = self.parts();
        let cage = TraceCage::current();
        let mut done = 0;
        while done < budget {
            let Some(header) = marker.worklist.pop() else {
                break;
            };
            // SAFETY: the exclusive pause binds the active worklist to its
            // own table and pins its old cells until this drain returns.
            marker.live_bytes += unsafe { mark_one(cage, header, table, &mut marker.worklist) };
            done += 1;
        }
        done
    }

    pub(crate) fn drain_full(self, parallel: bool) {
        if !parallel {
            self.drain_with_budget(usize::MAX);
            return;
        }
        let (marker, table, threads) = self.parts();
        let job = Arc::new(ParallelMark {
            trace_table: Arc::clone(table),
            pool: WorkPool::new(),
            live_bytes: AtomicUsize::new(0),
        });
        let helper = Arc::clone(&job);
        threads.run(
            || mark_worker(&job, &mut marker.worklist),
            move || {
                helper.pool.join();
                mark_worker(&helper, &mut Vec::new());
            },
        );
        marker.live_bytes += job.live_bytes.load(Ordering::Relaxed);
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
    pool: Mutex<Vec<Vec<Gray>>>,
    wake: Condvar,
    stop: AtomicBool,
    /// Helpers waiting for work.
    idle: AtomicUsize,
    helpers: AtomicUsize,
    live_bytes: AtomicUsize,
}

impl Concurrent {
    fn lock_pool(&self) -> MutexGuard<'_, Vec<Vec<Gray>>> {
        self.pool.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

/// One helper of a concurrent drain: visit gray headers until stopped,
/// waiting for the mutator to publish more while there are none.
fn concurrent_worker(job: &Concurrent) {
    let mut local: Vec<Gray> = Vec::new();
    let mut set_aside: Vec<Gray> = Vec::new();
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
/// `entry` names a gray header of a live old object only this thread visits.
unsafe fn visit_concurrent(
    cage: TraceCage,
    entry: Gray,
    job: &Concurrent,
    local: &mut Vec<Gray>,
    set_aside: &mut Vec<Gray>,
) -> usize {
    // SAFETY: per docstring.
    unsafe {
        let raw = entry.raw();
        let body = cage.resolve(&raw);
        let h = body.header();
        let Some(trace) = job.entries[usize::from(h.type_tag())] else {
            set_aside.push(entry);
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
            if let Some(gray) = cage.shade(child, true) {
                local.push(gray);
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
            set_aside.push(entry);
            return 0;
        }
        if first { body.account_live() } else { 0 }
    }
}

/// One parallel drain.
struct ParallelMark {
    trace_table: Arc<TraceTable>,
    pool: WorkPool<Gray>,
    live_bytes: AtomicUsize,
}

/// One worker of a parallel drain. Only the stopped phase creates jobs.
/// All helpers join before the phase releases its heap borrow.
fn mark_worker(job: &ParallelMark, local: &mut Vec<Gray>) {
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
/// `entry` names a gray header of a live object only this thread traces.
unsafe fn mark_one(
    cage: TraceCage,
    entry: Gray,
    trace_table: &TraceTable,
    local: &mut Vec<Gray>,
) -> usize {
    // SAFETY: per docstring.
    unsafe {
        let raw = entry.raw();
        let body = cage.resolve(&raw);
        let Some(first) = body.header().try_begin_visit() else {
            return 0;
        };
        let live = if first { body.account_live() } else { 0 };
        trace_table
            .bind(body)
            .trace(&mut crate::trace::BodyTracer::marking(cage, local));
        live
    }
}
