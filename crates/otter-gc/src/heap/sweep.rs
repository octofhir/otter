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
//! - [Units] encodes aligned offsets and spans relative to a regular page.
//! - [`SweepTotals`] — live statistics and reclaimed bytes of every walk.
//!
//! # Invariants
//! - A live cell contributes to exactly one row once. Page zero is reserved,
//!   so even all rows combined occupy fewer than 2^32 bytes of the cage.
//! - The pause seeds the shared totals with the nursery and large spaces.
//!   Helpers merge only the ordinary old pages each one actually claimed.
//! - The cycle pins its immutable dispatch table until all walks finish.
//! - The page base stays attached to its cleanup offsets until dispatch.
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

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::header::FREE_TAG;
use crate::page::{Page, PageCells};
use crate::stats::TYPE_TAG_COUNT;
use crate::trace::TraceTable;

const _: () = assert!(crate::compressed::MAX_CAGE_SIZE_BYTES <= u32::MAX as usize + 1);

/// What the walks of one cycle counted. These are disjoint physical cell
/// counts, never cumulative allocation totals or external buffer sizes.
pub(super) struct SweepTotals {
    /// Live cells by type tag.
    pub(super) live_count: [u32; TYPE_TAG_COUNT],
    /// Live cell bytes by type tag.
    pub(super) live_bytes: [u32; TYPE_TAG_COUNT],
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
    /// The same accounting applies to nursery, dedicated and ordinary pages.
    #[inline]
    pub(super) fn record_live(&mut self, tag: u8, size: usize) {
        let index = usize::from(tag);
        debug_assert!(u32::try_from(size).is_ok());
        self.live_count[index] += 1;
        self.live_bytes[index] += size as u32;
    }

    pub(super) fn absorb(&mut self, other: &Self) {
        for tag in 0..TYPE_TAG_COUNT {
            self.live_count[tag] += other.live_count[tag];
            self.live_bytes[tag] += other.live_bytes[tag];
        }
        self.reclaimed += other.reclaimed;
        self.retained = self.retained.saturating_add(other.retained);
    }
}

/// Ordinary sweep claims always describe one page. Its end fits too,
/// so the same unit can encode a cursor or a payload length.
struct Units(u16);

impl Units {
    #[inline]
    fn new(bytes: usize) -> Self {
        use crate::page::{CELL_SIZE, PAGE_SIZE};
        const { assert!(PAGE_SIZE / CELL_SIZE <= u16::MAX as usize) };
        debug_assert!(bytes <= PAGE_SIZE && bytes.is_multiple_of(CELL_SIZE));
        Self((bytes / CELL_SIZE) as u16)
    }

    #[inline]
    fn bytes(&self) -> u32 {
        u32::from(self.0) * crate::page::CELL_SIZE as u32
    }
}

pub(super) struct Hole {
    start: Units,
    size: Units,
}

impl Hole {
    pub(super) fn expand(&self, base: u32) -> (u32, u32) {
        (base + self.start.bytes(), self.size.bytes())
    }
}

/// Only a worker holding the sweep claim can enqueue a body.
pub(super) struct DeadBodies {
    base: u32,
    offsets: Vec<Units>,
}

impl DeadBodies {
    fn record(&mut self, cell: &crate::page::PageCell<'_>) {
        debug_assert!(cell.header().is_swept());
        self.offsets.push(Units::new(cell.offset()));
    }

    pub(super) fn base(&self) -> u32 {
        self.base
    }

    pub(super) fn into_entries(self) -> impl Iterator<Item = crate::compressed::RawGc> {
        self.offsets
            .into_iter()
            .map(move |offset| crate::compressed::RawGc(self.base + offset.bytes()))
    }
}

/// One walked page, for the collecting thread to apply.
pub(super) struct SweptPage {
    /// Its bump cursor: a dead run that reached the old cursor returns to
    /// bump space.
    pub(super) bump_cursor: u32,
    /// Bytes its survivors occupy.
    pub(super) allocated: u32,
    /// Dead runs to cap after cleanup, in page-local units.
    pub(super) free_ranges: Vec<Hole>,
    /// Dead cells with a reclamation hook: the original header retains its tag.
    pub(super) reclaim: DeadBodies,
}

/// A single-use borrow of a retired page. Only the successful claimant
/// can issue it, and its lifetime cannot exceed the pinned sweep.
pub(crate) struct SweepClaim<'s>(&'s u32);

impl SweepClaim<'_> {
    pub(crate) fn offset(self) -> u32 {
        *self.0
    }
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
    /// Retire the complete marked page set from allocation before sharing it.
    /// No caller can substitute another heap's pages or dispatch table.
    pub(super) fn begin(
        mark: super::major::FinalMark<'_>,
        totals: SweepTotals,
    ) -> (&mut super::GcHeap, Self) {
        let heap = mark.into_heap();
        assert!(heap.sweeping.is_none(), "overlapping sweep cycles");
        // A sweep can free or repurpose any restored header.
        heap.restored_disposal = None;
        let pages = heap
            .old_space
            .pages()
            .iter()
            .map(Page::cage_offset)
            .collect();
        heap.old_space.begin_sweep();
        let sweep = Self {
            pages,
            next: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
            trace_table: Arc::clone(&heap.trace_table),
            swept: Mutex::new(Vec::new()),
            totals: Mutex::new(totals),
        };
        (heap, sweep)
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

    /// The index saturates at the page count, even across repeated empty
    /// polls. Only the successful claimant can construct the walk.
    fn claim(&self) -> Option<PageCells<'_>> {
        let index = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |i| {
                (i < self.pages.len()).then_some(i + 1)
            })
            .ok()?;
        // The sweep retired these pages, the index is unique and the
        // collector cannot apply this page until the walk publishes it.
        Some(PageCells::claimed_old_page(SweepClaim(&self.pages[index])))
    }

    /// Walk at most `limit` pages and return the number completed here.
    pub(super) fn sweep_pages(&self, limit: usize) -> usize {
        if limit == 0 {
            return 0;
        }
        let Some(mut cells) = self.claim() else {
            return 0;
        };
        let trace_table = &self.trace_table;
        let mut totals = SweepTotals::default();
        let mut walked = 0;
        loop {
            let page = sweep_page(cells, trace_table, &mut totals);
            self.swept
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(page);
            self.finished.fetch_add(1, Ordering::Release);
            walked += 1;
            if walked == limit {
                break;
            }
            let Some(next) = self.claim() else { break };
            cells = next;
        }
        self.totals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .absorb(&totals);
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
    assert!(
        cells.limit() <= crate::page::PAGE_SIZE,
        "old sweep requires a regular page"
    );
    let base = cells.cage_offset();
    let live_bytes = cells.metadata.live_bytes();
    let mut swept = SweptPage {
        bump_cursor: crate::page::PAGE_HEADER_SIZE as u32,
        allocated: 0,
        free_ranges: Vec::new(),
        reclaim: DeadBodies {
            base,
            offsets: Vec::new(),
        },
    };
    if live_bytes == 0 {
        // No allocator or subsequent sweep will see these headers. The page
        // is reaped as a unit, so leave plain cells untouched. Keep the swept
        // bit for hooks in case a destructor unwinds during application.
        for cell in cells {
            let h = cell.header();
            let size = h.size_bytes() as usize;
            let tag = h.type_tag();
            if tag != FREE_TAG && !h.is_swept() {
                totals.reclaimed += size;
                if trace_table.needs_cleanup(tag) {
                    h.set_swept();
                    swept.reclaim.record(&cell);
                }
            }
        }
        return swept;
    }
    // The end of the previous survivor is both the start of the next
    // possible hole and the final cursor when no more cells survive.
    for cell in cells {
        let offset = cell.offset();
        let h = cell.header();
        let size = h.size_bytes() as usize;
        let aligned = cell.aligned();
        let tag = h.type_tag();
        let (marked, already_swept) = h.sweep_status();
        if tag != FREE_TAG && marked {
            h.clear_mark();
            totals.record_live(tag, size);
            swept.allocated += aligned as u32;
            let start = swept.bump_cursor as usize;
            if offset != start {
                swept.free_ranges.push(Hole {
                    start: Units::new(start),
                    size: Units::new(offset - start),
                });
            }
            swept.bump_cursor = (offset + aligned) as u32;
        } else {
            // Reclaim exactly once: a second drop would double-free what
            // the payload owns. Fillers own nothing.
            if tag != FREE_TAG && !already_swept {
                h.set_swept();
                if trace_table.needs_cleanup(tag) {
                    swept.reclaim.record(&cell);
                }
                totals.reclaimed += size;
            }
        }
    }
    totals.retained = totals.retained.saturating_add(swept.allocated as u64);
    swept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_page_round_trips_cleanup_and_hole_bounds() {
        use crate::page::{CELL_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE};
        assert_eq!(size_of::<Units>(), 2);
        assert_eq!(size_of::<Hole>(), 4);
        let base = (crate::compressed::MAX_CAGE_SIZE_BYTES - PAGE_SIZE) as u32;
        let cleanup = DeadBodies {
            base,
            offsets: vec![
                Units::new(PAGE_HEADER_SIZE),
                Units::new(PAGE_SIZE - CELL_SIZE),
            ],
        };
        let offsets: Vec<_> = cleanup.into_entries().map(|raw| raw.offset()).collect();
        assert_eq!(
            offsets,
            [
                base + PAGE_HEADER_SIZE as u32,
                base + (PAGE_SIZE - CELL_SIZE) as u32
            ]
        );
        let size = PAGE_SIZE - PAGE_HEADER_SIZE - CELL_SIZE;
        let hole = Hole {
            start: Units::new(PAGE_HEADER_SIZE),
            size: Units::new(size),
        };
        assert_eq!(hole.expand(base), (offsets[0], size as u32));
    }

    #[test]
    fn merged_counters_cover_the_full_usable_cage() {
        let mut pause = SweepTotals::default();
        let mut worker = SweepTotals::default();
        let page = crate::page::PAGE_SIZE;
        let limit = crate::compressed::MAX_CAGE_SIZE_BYTES - page;
        pause.record_live(1, limit - page);
        worker.record_live(1, page);
        pause.absorb(&worker);
        assert_eq!(pause.live_bytes[1] as usize, limit);
        assert_eq!(pause.live_count[1], 2);
    }
}
