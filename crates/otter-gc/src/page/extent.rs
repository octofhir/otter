//! Checked extents for a page reservation, filler or header walk.
//!
//! # Contents
//! - [VacantCells] binds a checked vacancy to its page until the filler is written.
//! - [filler_payload] checks a discard interval without issuing write permission.
//! - [PublishedCells] advances only past a complete cell within a fixed limit.
//!
//! # Invariants
//! Arithmetic stays relative to the region until the final cage lookup.
//! Neither failure nor overflow may advance a cursor or include page metadata.
//!
//! # See also
//! - [super::Page] owns the mapping and publishes completed cells.

#![forbid(unsafe_code)]

use super::{CELL_SIZE, GcHeader, HEADER_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE, Page, align_up};
use std::ops::Range;

#[inline(always)]
pub(super) fn check_reservation(offset: u32, aligned: usize) {
    let start = offset as usize;
    assert!(start.is_multiple_of(CELL_SIZE) && start % PAGE_SIZE >= PAGE_HEADER_SIZE);
    assert!(aligned > HEADER_SIZE && aligned.is_multiple_of(CELL_SIZE));
    assert!(aligned - 1 <= (u32::MAX - offset) as usize);
}

/// Geometry alone never authorizes a write.
#[inline]
fn published(page: &Page, offset: u32, size: usize) -> Range<usize> {
    let start = offset
        .checked_sub(page.cage_offset())
        .expect("range before page") as usize;
    let end = start.checked_add(size).expect("range size overflow");
    let limit = page.header().bump_cursor();
    assert!(page.span_pages() == 1 && limit <= PAGE_SIZE && end <= limit);
    assert!(start >= PAGE_HEADER_SIZE && start.is_multiple_of(CELL_SIZE));
    assert!(size >= HEADER_SIZE && size.is_multiple_of(CELL_SIZE));
    start..end
}

pub(super) fn filler_payload(page: &Page, offset: u32, size: usize) -> Range<usize> {
    let range = published(page, offset, size);
    range.start + HEADER_SIZE..range.end
}

/// Single-use write authority. Neither an arbitrary page nor an in-bounds
/// coordinate can be substituted after the allocator proves vacancy.
pub(super) struct VacantCells<'a> {
    page: &'a Page,
    bytes: Range<usize>,
}

impl<'a> VacantCells<'a> {
    #[inline]
    pub(super) fn claimed(vacant: crate::space::VacantRange<'a>) -> Self {
        let (page, offset, size) = vacant.into_parts();
        assert_eq!(page.header().space(), super::SpaceKind::Old);
        Self {
            page,
            bytes: published(page, offset, size),
        }
    }

    #[inline]
    pub(super) fn unused(page: &'a mut Page) -> Option<Self> {
        assert_eq!(page.span_pages(), 1);
        let start = page.header().bump_cursor();
        assert!((PAGE_HEADER_SIZE..=PAGE_SIZE).contains(&start) && start.is_multiple_of(CELL_SIZE));
        (start < PAGE_SIZE).then_some(Self {
            page,
            bytes: start..PAGE_SIZE,
        })
    }

    #[inline]
    pub(super) fn offset(&self) -> u32 {
        self.page.cage_offset() + self.bytes.start as u32
    }

    #[inline]
    pub(super) fn fill(self) -> usize {
        const {
            assert!(CELL_SIZE >= size_of::<GcHeader>());
        }
        let len = self.bytes.len();
        let filler = GcHeader::new_free(len as u32);
        self.write_filler(filler);
        len
    }
}

/// Only checked cell extents can advance a walk. Never borrow the
/// entire page as bytes: payloads may be changing during the walk.
pub(super) struct PublishedCells(std::ops::Range<usize>);

impl PublishedCells {
    pub(super) fn new(limit: usize, capacity: usize) -> Self {
        assert!((PAGE_HEADER_SIZE..=capacity).contains(&limit) && limit.is_multiple_of(CELL_SIZE));
        Self(PAGE_HEADER_SIZE..limit)
    }

    pub(super) fn seek_sever(&mut self, offset: usize) {
        assert!(self.0.contains(&offset) && offset.is_multiple_of(CELL_SIZE));
        self.0.start = offset;
    }

    pub(super) fn limit(&self) -> usize {
        self.0.end
    }

    #[inline]
    pub(super) fn offset(&self) -> Option<usize> {
        (!self.0.is_empty()).then_some(self.0.start)
    }

    #[inline]
    pub(super) fn advance(&mut self, size: usize) -> usize {
        assert!(
            (size_of::<GcHeader>()..=self.0.len()).contains(&size),
            "invalid cell extent"
        );
        // Both ends are aligned, so rounding a fitting size still fits.
        let aligned = align_up(size, CELL_SIZE);
        self.0.start += aligned;
        aligned
    }
}
