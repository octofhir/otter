//! The collecting thread's side of old-space sweeping: one cycle per full
//! collection, finished in its pause or behind it on the helper threads.
//!
//! A full collection's pause ends once the old pages are closed to
//! allocation and their walk is handed to an [`OldSweep`]. A
//! collection that must release memory, or an old space too small to
//! share, walks every page before the pause ends. Otherwise the helpers'
//! background job walks them while the mutator runs; the mutator applies
//! the pages that finished whenever it refills old allocation space, walks
//! one more page itself when it needs room, and the cycle completes when
//! the last page is applied or something needs the whole heap swept.
//!
//! # Contents
//! - [FinalMark::start_old_sweep] — the pause's hand-off.
//! - `GcHeap::drain_old_sweep` / `GcHeap::help_old_sweep` — applying
//!   finished pages, and walking one, from allocation slow paths.
//! - `GcHeap::complete_old_sweep` and [`GcHeap::finish_sweeping`] — the
//!   cycle's end: every page applied, dead pages reaped, statistics,
//!   external releases and allocation limits committed.
//!
//! # Invariants
//! - At most one cycle exists. Every collection, marking start, heap walk
//!   and the heap's drop completes it first, so the walks never meet a
//!   collector or the next cycle's marks.
//! - A finished page is applied in one step. All hooks run before any
//!   hole is capped and listed. A release cycle withholds every capped
//!   range until after discarding its unused payload.
//! - A hook panic propagates after the detached pages are applied. A full
//!   join also commits the cycle before returning the failure to its caller.
//! - The shared sweep owns the only aggregate of the pause and worker counts.
//! - The background job holds the helpers: nothing else posts a job to
//!   them until the cycle completes, which joins it.
//!
//! # See also
//! - [`super::sweep`] — the page walk.
//! - [`super::allocation_limits`] — the limits a completed sweep sets.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Instant;

use super::sweep::{OldSweep, SweepTotals};
use super::{GcHeap, major::FinalMark};
use crate::collection_goal::FullGcGoal;
use crate::space::{NewSpace, OldSpace};

/// A release pause transfers its withheld holes together with the two
/// spaces they belong to. Only the completed sweep can issue this grant.
pub(crate) struct SweptMemory<'h> {
    old: &'h mut OldSpace,
    nursery: &'h mut NewSpace,
    holes: Vec<(u32, u32)>,
}

impl<'h> SweptMemory<'h> {
    pub(crate) fn into_parts(self) -> (&'h mut OldSpace, &'h mut NewSpace, Vec<(u32, u32)>) {
        (self.old, self.nursery, self.holes)
    }
}

/// Old pages from which a throughput collection sweeps them behind its
/// pause, on the helper threads.
const CONCURRENT_SWEEP_MIN_PAGES: usize = 8;
/// Old pages from which a sweep finished in a pause runs on the helper
/// threads too.
const PARALLEL_SWEEP_MIN_PAGES: usize = 32;

/// One full collection's sweep of its old pages.
pub(super) struct SweepCycle {
    sweep: Arc<OldSweep>,
    /// The helpers run the walk as their background job.
    background: bool,
    /// Pages applied so far.
    applied: usize,
    /// Bases of the applied pages without survivors.
    dead: Vec<u32>,
    /// Free ranges held back until the cycle's end, when it releases memory.
    deferred_ranges: Option<Vec<(u32, u32)>>,
    pause_start: Instant,
    pause_end: Instant,
    /// The old generation's size before the collection, when the allocation
    /// limits follow this sweep.
    limits: Option<u64>,
}

impl FinalMark<'_> {
    /// Hand the old pages to a new sweep cycle at the end of a full
    /// collection's pause, and finish it here unless the helpers can take
    /// it behind the pause.
    pub(super) fn start_old_sweep(
        self,
        totals: SweepTotals,
        goal: FullGcGoal,
        pause_start: Instant,
        limits: Option<u64>,
    ) {
        let (heap, sweep) = OldSweep::begin(self, totals);
        let behind = goal == FullGcGoal::Throughput
            && sweep.page_count() >= CONCURRENT_SWEEP_MIN_PAGES
            && heap.gc_threads.workers() > 1;
        let cycle = heap.sweeping.insert(SweepCycle {
            sweep: Arc::new(sweep),
            background: false,
            applied: 0,
            dead: Vec::new(),
            deferred_ranges: (goal == FullGcGoal::ReleaseMemory).then(Vec::new),
            pause_start,
            pause_end: Instant::now(),
            limits,
        });
        // Attach the cycle before publishing work. Even during unwinding
        // heap teardown can join workers before returning pages to the cage.
        if behind {
            let job = Arc::clone(&cycle.sweep);
            cycle.background = heap.gc_threads.start_background(move || {
                job.sweep_pages(usize::MAX);
            }) != 0;
        } else {
            heap.complete_old_sweep();
        }
    }
}

impl GcHeap {
    /// Apply the pages that finished since the last call; complete the
    /// cycle once every page is applied.
    pub(super) fn drain_old_sweep(&mut self) {
        let Some(cycle) = self.sweeping.as_ref() else {
            return;
        };
        if cycle.sweep.finished() == cycle.applied {
            return;
        }
        if self
            .apply_swept()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        {
            self.complete_old_sweep();
        }
    }

    /// Before old space takes a fresh page: apply what finished, and while
    /// that leaves nothing to reuse, walk one more unclaimed page on this
    /// thread.
    pub(super) fn help_old_sweep(&mut self) {
        self.drain_old_sweep();
        while let Some(cycle) = self.sweeping.as_ref() {
            if self.old_space.has_reusable_space() || cycle.sweep.all_claimed() {
                return;
            }
            cycle.sweep.sweep_pages(1);
            self.drain_old_sweep();
        }
    }

    /// Complete any sweep in progress: walk every page still unclaimed,
    /// wait for the helpers, and apply and commit everything. A heap walk
    /// or a host inspection of the heap calls this first.
    pub fn finish_sweeping(&mut self) {
        self.complete_old_sweep();
    }

    /// See [`Self::finish_sweeping`].
    pub(super) fn complete_old_sweep(&mut self) {
        if let Err(panic) = self.join_old_sweep() {
            std::panic::resume_unwind(panic);
        }
    }

    /// Keep cleanup failures separate from worker or page invariant failures.
    /// Shutdown still has other spaces to dispose after this join.
    pub(super) fn join_old_sweep(&mut self) -> std::thread::Result<()> {
        let Some(cycle) = self.sweeping.as_ref() else {
            return Ok(());
        };
        if cycle.background {
            cycle.sweep.sweep_pages(usize::MAX);
            self.gc_threads.join_background();
        } else if cycle.sweep.page_count() >= PARALLEL_SWEEP_MIN_PAGES
            && self.gc_threads.workers() > 1
        {
            let helper = Arc::clone(&cycle.sweep);
            self.gc_threads.run(
                || {
                    cycle.sweep.sweep_pages(usize::MAX);
                },
                move || {
                    helper.sweep_pages(usize::MAX);
                },
            );
        } else {
            cycle.sweep.sweep_pages(usize::MAX);
        }
        let cleanup = self.apply_swept();
        let mut cycle = self.sweeping.take().expect("completed sweep");
        debug_assert_eq!(cycle.applied, cycle.sweep.page_count());
        let totals = Arc::into_inner(cycle.sweep)
            .expect("all sweep workers joined")
            .into_totals();
        let _ = self.old_space.reap_swept_pages(&cycle.dead);
        // The walks whitened every surviving cell.
        self.marks_white = true;
        // All dead-cell and backing-store finalizers have completed. This is
        // the sole ledger commit shared by full, split and incremental sweep.
        self.drain_shared_external_releases();
        if self.max_heap_bytes != 0 {
            self.tracked_bytes = totals.retained.saturating_add(self.reserved_bytes);
        }
        if let Some(ranges) = cycle.deferred_ranges.take() {
            // Ordinary scavenges reuse this buffer. A release pause should
            // also reclaim spare capacity left by a large remembered set.
            self.remembered_parents.shrink_to_fit();
            // Both LABs retired before the walk. No worker or finalizer
            // can access the withheld ranges after the join above.
            SweptMemory {
                old: &mut self.old_space,
                nursery: &mut self.new_space,
                holes: ranges,
            }
            .release();
        }
        let reclaimed = totals.reclaimed;
        self.stats.last_full_reclaimed = reclaimed;
        self.stats.total_full_reclaimed = self.stats.total_full_reclaimed.saturating_add(reclaimed);
        self.gc_stats.last_gc_reclaimed_bytes = reclaimed;
        // Commit the per-tag counters the walks gathered, so a full
        // collection pays for at most one heap walk.
        let mut live_bytes = 0_usize;
        for tag in 0..crate::stats::TYPE_TAG_COUNT {
            let row = &mut self.gc_stats.by_type[tag];
            row.live_bytes = totals.live_bytes[tag] as usize;
            row.live_count = u64::from(totals.live_count[tag]);
            live_bytes += row.live_bytes;
        }
        self.rows_live_bytes = live_bytes;
        if let Some(before) = cycle.limits {
            self.recompute_allocation_limits(cycle.pause_start, cycle.pause_end, before);
        }
        cleanup.map(|_| ())
    }

    /// Apply every page that finished: run its dead cells' hooks, give its
    /// header the walk's result, then list its free ranges.
    /// Keep the job attached to the heap during host callbacks so unwinding
    /// cannot detach a running worker. Return whether all pages were applied.
    fn apply_swept(&mut self) -> std::thread::Result<bool> {
        let cycle = self.sweeping.as_mut().expect("active sweep");
        let mut result = Ok(());
        for page in cycle.sweep.take_swept() {
            let base = page.reclaim.base();
            let cleanup = page.reclaim.finish(&self.trace_table, &mut self.host_refs);
            result = result.and(cleanup);
            cycle.applied += 1;
            if page.allocated == 0 {
                self.old_space.apply_dead_page(base);
                cycle.dead.push(base);
                continue;
            }
            let ranges = page.free_ranges.iter().map(|hole| hole.expand(base));
            self.old_space.apply_swept_page(
                base,
                page.bump_cursor as usize,
                page.allocated as usize,
                ranges,
                cycle.deferred_ranges.as_mut(),
            );
        }
        result.map(|_| cycle.applied == cycle.sweep.page_count())
    }

    /// Whether a sweep cycle is in progress.
    #[must_use]
    pub fn is_sweeping(&self) -> bool {
        self.sweeping.is_some()
    }
}

#[cfg(test)]
#[path = "sweeping_tests.rs"]
mod tests;
