//! Old-space sweeping: one walk per page, in a collection's pause or on the
//! heap's helper threads while the mutator runs.
//!
//! # Contents
//! - [`OldSweep`] — the old pages of one cycle, claimed one at a time by an
//!   atomic index: by the helpers' background job and by the collecting
//!   thread when it needs room or the cycle's end. Finished pages wait in it
//!   for the collecting thread.
//! - [`SweptPage`] — what one walk found: the page's new bump cursor and
//!   allocated bytes, its free ranges, and the dead cells whose reclamation
//!   hooks must run.
//! - [`SweepTotals`] — live statistics and reclaimed bytes of every walk.
//!
//! # Invariants
//! - The cycle pins its immutable dispatch table until all walks finish.
//! - Each page is walked by exactly one thread. The walk changes only
//!   atomic flags. The collector installs fillers after all reclamation
//!   hooks on the page have seen the original headers.
//! - No reclamation hook runs during a walk: a dead cell with a drop,
//!   finalize or host-release hook is recorded by offset, and the
//!   collecting thread reclaims it before listing any of the page's free
//!   ranges, so every recorded payload is intact when its hook runs.
//! - A page without live bytes is walked only to record hooks; the cycle's
//!   end reaps it whole.
//! - The pages are the old space's pages in the collection's pause. Until a
//!   page's result is applied, nothing allocates into it, reads its header
//!   fields the walk sets, or walks its cells.
//!
//! # See also
//! - `super::sweeping` — the collecting thread's side: starting a cycle,
//!   applying finished pages and completing it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::header::FREE_TAG;
use crate::page::{Page, PageCells};
use crate::stats::TYPE_TAG_COUNT;
use crate::trace::TraceTable;

/// What the walks of one cycle counted.
pub(super) struct SweepTotals {
    /// Live cells by type tag.
    pub(super) live_count: [u64; TYPE_TAG_COUNT],
    /// Live cell bytes by type tag.
    pub(super) live_bytes: [usize; TYPE_TAG_COUNT],
    /// Bytes of cells found dead.
    pub(super) reclaimed: usize,
    /// Allocated bytes the surviving pages keep.
    pub(super) retained: u64,
}

impl Default for SweepTotals {
    fn default() -> Self {
        Self {
            live_count: [0; TYPE_TAG_COUNT],
            live_bytes: [0; TYPE_TAG_COUNT],
            reclaimed: 0,
            retained: 0,
        }
    }
}

impl SweepTotals {
    pub(super) fn absorb(&mut self, other: &Self) {
        for tag in 0..TYPE_TAG_COUNT {
            self.live_count[tag] = self.live_count[tag].wrapping_add(other.live_count[tag]);
            self.live_bytes[tag] = self.live_bytes[tag].wrapping_add(other.live_bytes[tag]);
        }
        self.reclaimed += other.reclaimed;
        self.retained = self.retained.saturating_add(other.retained);
    }
}

/// One walked page, for the collecting thread to apply.
pub(super) struct SweptPage {
    /// The page's cage offset.
    pub(super) base: u32,
    /// Its bump cursor: a dead run that reached the old cursor returns to
    /// bump space.
    pub(super) bump_cursor: usize,
    /// Bytes its survivors occupy.
    pub(super) allocated: usize,
    /// Whether no cell on it survived: it is reaped whole.
    pub(super) dead: bool,
    /// Dead runs to cap after cleanup, page-absolute cage offset and length.
    pub(super) free_ranges: Vec<(u32, usize)>,
    /// Dead cells with a reclamation hook: the original header retains its tag.
    pub(super) reclaim: Vec<crate::compressed::RawGc>,
}

/// The old pages one cycle sweeps.
pub(super) struct OldSweep {
    pages: Box<[u32]>,
    next: AtomicUsize,
    finished: AtomicUsize,
    trace_table: Arc<TraceTable>,
    swept: Mutex<Vec<SweptPage>>,
    totals: Mutex<SweepTotals>,
}

impl OldSweep {
    /// A cycle over `pages`, which the collection's pause just marked.
    pub(super) fn new(pages: &[Page], trace_table: Arc<TraceTable>) -> Arc<Self> {
        Arc::new(Self {
            pages: pages.iter().map(Page::cage_offset).collect(),
            next: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
            trace_table,
            swept: Mutex::new(Vec::new()),
            totals: Mutex::new(SweepTotals::default()),
        })
    }

    /// Pages the cycle walks.
    pub(super) fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Whether every page has been claimed by some thread.
    pub(super) fn all_claimed(&self) -> bool {
        self.next.load(Ordering::Relaxed) >= self.pages.len()
    }

    /// Whether every page's result waits or was taken.
    pub(super) fn all_finished(&self) -> bool {
        self.finished() == self.pages.len()
    }

    /// Pages whose walk ended, taken or not.
    pub(super) fn finished(&self) -> usize {
        self.finished.load(Ordering::Acquire)
    }

    /// Claim and walk pages until `limit` were walked or none is left;
    /// returns how many this call walked.
    ///
    /// # Safety
    /// The cycle's pages are live old pages whose headers up to their bump
    /// cursors are valid and whose colors are final, and the invariants of
    /// the module hold for every page not yet applied.
    pub(super) unsafe fn sweep_pages(&self, limit: usize) -> usize {
        let trace_table = &self.trace_table;
        let mut totals = SweepTotals::default();
        let mut walked = 0;
        while walked < limit {
            let index = self.next.fetch_add(1, Ordering::Relaxed);
            if index >= self.pages.len() {
                break;
            }
            // SAFETY: this thread claimed the page; per the caller.
            let cells = unsafe { PageCells::claimed_old_page(self.pages[index]) };
            let page = sweep_page(cells, trace_table, &mut totals);
            self.swept
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(page);
            self.finished.fetch_add(1, Ordering::Release);
            walked += 1;
        }
        if walked != 0 {
            self.totals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .absorb(&totals);
        }
        walked
    }

    /// The pages walked since the last call.
    pub(super) fn take_swept(&self) -> Vec<SweptPage> {
        std::mem::take(&mut *self.swept.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The statistics of every walk, once all pages finished.
    pub(super) fn into_totals(self) -> SweepTotals {
        debug_assert!(self.all_finished());
        self.totals
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Classify cells without overwriting dead bodies or their headers.
/// The final dead run returns to bump space instead of the free list.
fn sweep_page(
    cells: PageCells<'_>,
    trace_table: &TraceTable,
    totals: &mut SweepTotals,
) -> SweptPage {
    let base = cells.metadata.cage_offset;
    let cursor = cells.metadata.bump_cursor();
    let live_bytes = cells.metadata.live_bytes();
    let mut swept = SweptPage {
        base,
        bump_cursor: cursor,
        allocated: 0,
        dead: live_bytes == 0,
        free_ranges: Vec::new(),
        reclaim: Vec::new(),
    };
    if swept.dead {
        // No allocator or subsequent sweep will see these headers. The page
        // is reaped as a unit, so leave plain cells untouched. Keep the swept
        // bit for hooks in case a destructor unwinds during application.
        for cell in cells {
            let h = cell.header;
            let size = h.size_bytes() as usize;
            let tag = h.type_tag();
            if tag != FREE_TAG && !h.is_swept() {
                totals.reclaimed += size;
                if trace_table.needs_cleanup(tag) {
                    h.set_swept();
                    swept
                        .reclaim
                        .push(crate::compressed::RawGc(base + cell.offset as u32));
                }
            }
        }
        return swept;
    }
    let mut run_start: Option<usize> = None;
    let mut run_bytes = 0usize;
    for cell in cells {
        let offset = cell.offset;
        let h = cell.header;
        let size = h.size_bytes() as usize;
        let aligned = cell.aligned;
        let tag = h.type_tag();
        let (marked, already_swept) = h.sweep_status();
        if tag != FREE_TAG && marked {
            h.clear_mark();
            let index = tag as usize;
            totals.live_count[index] = totals.live_count[index].wrapping_add(1);
            totals.live_bytes[index] = totals.live_bytes[index].wrapping_add(size);
            swept.allocated += aligned;
            if let Some(start) = run_start.take() {
                swept
                    .free_ranges
                    .push((base + start as u32, std::mem::take(&mut run_bytes)));
            }
        } else {
            // Reclaim exactly once: a second drop would double-free what
            // the payload owns. Fillers own nothing.
            if tag != FREE_TAG && !already_swept {
                if trace_table.needs_cleanup(tag) {
                    swept
                        .reclaim
                        .push(crate::compressed::RawGc(base + cell.offset as u32));
                }
                h.set_swept();
                totals.reclaimed += size;
            }
            run_start.get_or_insert(offset);
            run_bytes += aligned;
        }
    }
    if let Some(start) = run_start {
        // The final dead run touches the bump cursor: it returns to
        // bump allocation.
        debug_assert_eq!(start + run_bytes, cursor);
        swept.bump_cursor = start;
    }
    totals.retained = totals.retained.saturating_add(swept.allocated as u64);
    swept
}
