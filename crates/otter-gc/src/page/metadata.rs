//! Typed page metadata for the process-wide cage.
//!
//! # Contents
//! [PageHeader] stores the published extent, generation and accounting.
//! The run length belongs to [ReservedPage] alone.
//!
//! # Invariants
//! Page zero is reserved. Every byte count fits a u32 even for the largest
//! spanning run. Nursery ages are in cells and include the full-page end.
//! The cage lock hands a slot to a single owner. Activation resets all fields
//! before publication. Readers borrow a run or a collector phase, never the
//! lifetime of the table. Discarding physical payload pages cannot erase it.
//!
//! # See also
//! [super::storage] consumes a reservation on activation or image restore.

#![forbid(unsafe_code)]

use super::{
    CELL_SIZE, GcHeader, HEADER_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE, ReservedPage, SpaceKind,
    align_up,
};
use crate::compressed::MAX_CAGE_SIZE_BYTES;
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering::Relaxed};

/// Concurrent metadata for one active run. Only its first index is used.
pub struct PageHeader {
    pub(super) space: AtomicU16,
    pub(super) age_mark: AtomicU16,
    pub(super) bump_cursor: AtomicU32,
    pub(super) allocated_bytes: AtomicU32,
    pub(super) live_bytes: AtomicU32,
}

const _: () = assert!(size_of::<PageHeader>() == 16);
const _: () = assert!(MAX_CAGE_SIZE_BYTES - PAGE_SIZE <= u32::MAX as usize);
const _: () = assert!(PAGE_SIZE / CELL_SIZE <= u16::MAX as usize);

// Zero-initialized so untouched slots require no physical pages at startup.
static HEADERS: [PageHeader; MAX_CAGE_SIZE_BYTES / PAGE_SIZE] = [const {
    PageHeader {
        space: AtomicU16::new(0),
        age_mark: AtomicU16::new(0),
        bump_cursor: AtomicU32::new(0),
        allocated_bytes: AtomicU32::new(0),
        live_bytes: AtomicU32::new(0),
    }
}; MAX_CAGE_SIZE_BYTES / PAGE_SIZE];

impl PageHeader {
    #[inline(always)]
    fn slot(offset: u32) -> &'static Self {
        &HEADERS[offset as usize / PAGE_SIZE]
    }

    #[inline]
    pub(super) fn initialize(
        run: &mut ReservedPage,
        space: SpaceKind,
        end: usize,
        allocated: usize,
    ) {
        debug_assert!(end <= run.count() as usize * PAGE_SIZE);
        debug_assert!(allocated <= end - PAGE_HEADER_SIZE);
        let slot = Self::slot(run.cage_offset());
        slot.bump_cursor.store(end as u32, Relaxed);
        slot.allocated_bytes.store(allocated as u32, Relaxed);
        slot.live_bytes.store(0, Relaxed);
        slot.age_mark
            .store((PAGE_HEADER_SIZE / CELL_SIZE) as u16, Relaxed);
        slot.space.store(space as u16, Relaxed);
    }

    #[inline]
    pub(super) fn for_run(run: &ReservedPage) -> &Self {
        Self::slot(run.cage_offset())
    }

    pub(super) fn claimed(claim: crate::heap::SweepClaim<'_>) -> (u32, &Self) {
        let base = claim.offset();
        (base, Self::slot(base))
    }

    /// Only a complete installation can publish its page accounting.
    #[inline(always)]
    pub(super) fn for_installed<'a, T, W: crate::heap::TailSlot>(
        cell: &super::Installed<'a, T, W>,
    ) -> &'a Self {
        Self::slot(cell.offset())
    }

    #[inline(always)]
    pub(crate) fn for_body<'a>(body: &'a crate::trace::TraceBody<'_>) -> &'a Self {
        Self::slot(body.raw().offset())
    }

    /// A sampled cell may still be under construction. Only read the owner.
    #[inline(always)]
    pub(crate) fn sampled_space(edge: crate::compressed::RawGc) -> SpaceKind {
        Self::slot(edge.offset()).space()
    }

    /// Current ownership. Phase handoff orders changes with worker reads.
    #[inline(always)]
    pub fn space(&self) -> SpaceKind {
        match self.space.load(Relaxed) {
            0 => SpaceKind::NewFrom,
            1 => SpaceKind::NewTo,
            2 => SpaceKind::Old,
            3 => SpaceKind::Large,
            4 => SpaceKind::NewLarge,
            _ => unreachable!("invalid page owner"),
        }
    }

    /// End of the evacuated prefix on a nursery page.
    #[inline]
    pub fn age_mark(&self) -> usize {
        self.age_mark.load(Relaxed) as usize * CELL_SIZE
    }

    /// Only the first successful marking visit charges this cell.
    #[inline]
    pub(crate) fn account_live(&self, cell: &GcHeader) -> usize {
        let size = cell.size_bytes() as usize;
        self.account_live_bytes(size);
        size
    }

    /// A newly reserved black buffer is charged as one contiguous extent.
    #[inline]
    pub(crate) fn account_live_bytes(&self, size: usize) {
        self.live_bytes.fetch_add(size as u32, Relaxed);
    }

    /// Check the published extent before a worker can claim a nursery
    /// cell. An invalid size must never strand other workers in a spin loop
    /// or copy bytes belonging to the next cell.
    #[inline]
    pub(crate) fn evacuation_size(&self, raw: crate::compressed::RawGc, size: usize) -> usize {
        debug_assert_eq!(self.space(), SpaceKind::NewFrom);
        let offset = raw.offset() as usize & (PAGE_SIZE - 1);
        let limit = self.bump_cursor();
        assert!(
            offset >= PAGE_HEADER_SIZE
                && offset.is_multiple_of(CELL_SIZE)
                && limit <= PAGE_SIZE
                && limit.is_multiple_of(CELL_SIZE)
                && size > HEADER_SIZE
                && size <= limit.saturating_sub(offset),
            "invalid nursery cell extent"
        );
        align_up(size, CELL_SIZE)
    }

    /// The mark is the first byte available to fresh allocations after
    /// the last flip. A cell starting exactly there has not survived yet.
    #[inline]
    pub(crate) fn survived(&self, offset: crate::compressed::RawGc) -> bool {
        debug_assert_eq!(self.space(), SpaceKind::NewFrom);
        (offset.offset() as usize & (PAGE_SIZE - 1)) < self.age_mark()
    }

    // These counters share the page with concurrent readers. Only markers
    // have multiple writers. Phase handoff, not counter reads, synchronizes
    // access to the cell contents.
    /// Published end of the cell area relative to the page base.
    #[inline]
    pub fn bump_cursor(&self) -> usize {
        self.bump_cursor.load(Relaxed) as usize
    }

    /// Bytes currently charged to allocation.
    #[inline]
    pub fn allocated_bytes(&self) -> usize {
        self.allocated_bytes.load(Relaxed) as usize
    }

    /// Marked bytes accumulated across marker workers.
    #[inline]
    pub fn live_bytes(&self) -> usize {
        self.live_bytes.load(Relaxed) as usize
    }
}
