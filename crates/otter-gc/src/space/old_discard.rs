//! Full-sweep physical release inside old-space holes and unused bump tails.
//!
//! # Contents
//! - [`OldSpace::discard_swept_unused_payload`] consumes only existing sweep facts.
//!
//! # Invariants
//! - Reclamation hooks and every trace/weak reader finish before discard.
//! - The sweep's maximal free runs belong to retained pages and are not listed yet.
//! - Each filler header retains its containing OS page.
//! - A page's bump suffix has no header, live cell or allocation lease to preserve.
//! - No address, allocation count, free-list fact or admission policy changes.
//!
//! # See also
//! - [`crate::heap::GcHeap::sweep_phase`] owns the shared full/split commit point.
//! - [`crate::compressed::discard`] owns OS rounding and no-touch remap failure.

use super::OldSpace;
use crate::compressed::discard;
use crate::header::HEADER_SIZE;
use crate::page::{PAGE_HEADER_SIZE, PAGE_SIZE};

impl OldSpace {
    /// Release physical pages inside recovered free runs and unused page tails.
    /// `ranges` is the sweep's existing vector of maximal, filler-capped runs.
    /// Whole dead pages must already have been reaped. Unsupported hosts and
    /// failed remaps preserve the unused bytes. Returns actual remapped bytes.
    ///
    /// # Safety
    /// The mutator and all marker/sweeper workers must be stopped, both LABs
    /// retired, and all weak/finalizer/payload readers finished. Every range
    /// must be nonempty, exclusively owned, FREE-capped and contained by one
    /// retained page's published bump interval. The free list must be clear;
    /// the caller publishes these same ranges only after this call returns.
    pub(crate) unsafe fn discard_swept_unused_payload(&self, ranges: &[(u32, usize)]) -> usize {
        let Some(granule) = discard::system_page_size() else {
            return 0;
        };
        debug_assert!(self.lab.is_none());
        let mut discarded = 0usize;
        for &(offset, bytes) in ranges {
            let page = self.pages.page(offset);
            let start = (offset - page.cage_offset()) as usize;
            let limit = page.header().bump_cursor();
            assert!(limit <= PAGE_SIZE && start >= PAGE_HEADER_SIZE && start <= limit);
            assert!((HEADER_SIZE..=limit - start).contains(&bytes));
            // SAFETY: only dead payload following the preserved metadata is
            // supplied, after all possible readers and before list publication.
            discarded = discarded.saturating_add(unsafe {
                discard::unused_range(
                    page.base_ptr().add(start + HEADER_SIZE),
                    bytes - HEADER_SIZE,
                    granule,
                )
            });
        }
        for page in self.pages.iter() {
            let cursor = page.header().bump_cursor();
            debug_assert!(cursor >= PAGE_HEADER_SIZE && cursor <= page.header().span_bytes());
            // SAFETY: a swept trailing dead run moved the cursor backwards;
            // neither it nor the already-unused suffix is in the walk/list.
            // Its reclamation hooks completed before the caller reached here.
            discarded = discarded.saturating_add(unsafe {
                discard::unused_range(
                    page.base_ptr().add(cursor),
                    page.header().span_bytes() - cursor,
                    granule,
                )
            });
        }
        discarded
    }
}
