//! Physical release of both generations at the end of a full sweep.
//!
//! # Contents
//! - [VacantPayload] pins a checked interval without live readers.
//! - [SweptMemory::release] consumes the withheld free ranges.
//!
//! # Invariants
//! - All readers and reclamation hooks finish before discard.
//! - The sweep's maximal free runs belong to retained pages. Publication
//!   happens once, after discard, even on hosts without physical release.
//! - Metadata lives outside the run. Empty pages can release every byte.
//!   Filler headers and all live payloads remain mapped.
//! - Inactive nursery pages have reset cursors. Active pages retain every
//!   byte up to their published cursors. Neither semispace loses capacity.
//!
//! # See also
//! - [crate::compressed::discard] owns OS rounding and remap failure.
//! - [crate::heap::GcHeap::finish_sweeping] completes all pending walks.

#![forbid(unsafe_code)]

use crate::heap::SweptMemory;
use crate::page::{PAGE_HEADER_SIZE, Page};

/// Page geometry alone cannot prove that remapping is safe. Only this
/// module sees the withheld runs and the fully retired allocation buffers.
pub(crate) struct VacantPayload<'p>(crate::page::DiscardRange<'p>);

impl VacantPayload<'_> {
    pub(crate) fn cage_bytes(self) -> std::ops::Range<usize> {
        self.0.cage_bytes()
    }
}

impl SweptMemory<'_> {
    /// Release unused nursery tails, swept holes and old page tails in
    /// one pass, then make all withheld ranges available for reuse.
    pub(crate) fn release(self) {
        let (old, nursery, ranges) = self.into_parts();
        nursery.cleanup.shrink_to_fit();
        debug_assert!(old.lab.is_none());
        debug_assert!(nursery.to.iter().all(|page| {
            page.header().bump_cursor() == PAGE_HEADER_SIZE && page.header().allocated_bytes() == 0
        }));

        let young = nursery
            .from
            .iter()
            .chain(&nursery.to)
            .map(Page::unused_suffix);
        let tails = old.pages.iter().map(Page::unused_suffix);
        let candidates = |granule| {
            // A hole includes its filler header. Skip subpage payloads
            // before looking up the owning page on fragmented heaps.
            let holes = ranges
                .iter()
                .filter(move |&&(_, bytes)| bytes as usize > granule)
                .map(|&(offset, bytes)| {
                    old.pages
                        .page(offset)
                        .filler_payload(offset, bytes as usize)
                });
            young.chain(holes).chain(tails).map(VacantPayload)
        };
        crate::compressed::discard::unused_ranges(candidates);
        crate::compressed::release_retained_pages();
        for (offset, bytes) in ranges {
            old.push_free_range(offset, bytes as usize);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compressed::{
        Cage,
        discard::{system_page_size, unused_ranges},
    };
    use crate::page::{PAGE_HEADER_SIZE, PAGE_SIZE, Page, SpaceKind};

    #[test]
    fn hole_discard_rounds_inward_and_retains_the_page() {
        Cage::ensure_default().unwrap();
        let mut page = Page::new(SpaceKind::Old).unwrap();
        let granule = system_page_size().unwrap_or(4096);
        assert!(granule < PAGE_SIZE / 2);
        let offset = page.cage_offset();
        let size = PAGE_SIZE - PAGE_HEADER_SIZE - crate::page::CELL_SIZE;
        let hole = page.bump_alloc(size).unwrap();
        let cursor = page.header().bump_cursor();
        let start = PAGE_HEADER_SIZE + crate::header::HEADER_SIZE;
        let end = cursor;
        let aligned_start = crate::page::align_up(start, granule);
        let aligned_end = end & !(granule - 1);
        let payload = || VacantPayload(page.filler_payload(hole, size));
        let base = offset as usize;
        assert_eq!(payload().cage_bytes(), base + start..base + end);
        let discarded = unused_ranges(|_| std::iter::once(payload()));
        assert_eq!(page.cage_offset(), offset);
        assert_eq!(page.header().bump_cursor(), cursor);
        assert_eq!(page.header().space(), SpaceKind::Old);
        assert!(
            !Cage::is_free_page(offset),
            "discard cannot return ownership"
        );
        assert_eq!(
            discarded,
            if system_page_size().is_some() {
                aligned_end - aligned_start
            } else {
                0
            }
        );
    }
}
