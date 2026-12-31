//! 256 KiB page-aligned heap region; the unit of cage allocation.
//!
//! Pages are carved from the [`crate::compressed::Cage`]. Every GC
//! object lives inside a page; an object pointer's page can be
//! recovered in O(1) with the bitmask `addr & !(PAGE_SIZE - 1)`.
//!
//! # Layout
//!
//! ```text
//! ┌────────────────────────────────────────────┐  ← page base
//! │  Reserved image word                       │
//! ├────────────────────────────────────────────┤  ← payload_start
//! │  Object 1 (GcHeader + payload)             │
//! │  Object 2 (GcHeader + payload)             │
//! │  …                                         │
//! └────────────────────────────────────────────┘
//! ```
//!
//! # Contents
//!
//! - [`PAGE_SIZE`] and [`PAGE_HEADER_SIZE`] define the physical layout.
//! - [`SpaceKind`] — which space currently owns the page.
//! - [`FreshCell`] — disjoint header and body storage for allocation and evacuation.
//! - [`crate::space::VacantRange`] authorizes old-page filler publication.
//! - [`DiscardRange`] keeps release candidates bound to their backing page.
//! - [`PageCells`] walks a published prefix with one pinned address per cell.
//! - [PageHeader] holds typed counters outside the physical run.
//! - [`Page`] — owning handle that returns the cage page on `Drop`.
//! - [RootPage] owns fixed root arrays outside the cage.
//! - [records] splits page intervals into fixed-stride Rust arrays.
//! - [storage] initializes one typed extent for a new cell, page, filler or image.
//! - [`ReservedPage`] — an untouched run activated by a header or a complete image.
//!
//! # Invariants
//!
//! - Page retirement writes the filler before advancing the published end.
//!   Free-list ownership lives outside the cage.
//! - Only initialized pages expose a header. Each owns a single cage run.
//! - Space and age changes require an exclusive page borrow. Initializing a fresh
//!   or reserved page writes a complete header before borrowing it.
//! - Page size is a power of two. Compressed offsets index metadata directly.
//! - `bump_cursor` is byte offset from page base; objects live in
//!   `[PAGE_HEADER_SIZE, bump_cursor)`.
//! - Old-to-young stores record parent objects in the heap store buffer.
//! - The first cell follows one reserved, aligned image word.
//!
//! # See also
//!
//! - [`crate::compressed`] — cage backing the page.
//! - GC architecture plan §2.3, §6 (page shape).

#![forbid(unsafe_code)]

mod extent;
mod metadata;
pub use metadata::PageHeader;
mod roots;
pub use roots::RootPage;
mod records;
pub use records::inline_offset;
pub(crate) use records::{RecordPage, record_length};
mod storage;
use extent::{PublishedCells, VacantCells};
pub use storage::Page;
pub(crate) use storage::{Bank, Prefix, Storage, Vacancy, fixed_bytes};

use crate::OBJECT_ALIGNMENT;
use crate::compressed::RawGc;
pub(crate) use crate::compressed::ReservedPage;
use crate::compressed::cage_base;
use crate::header::{GcHeader, HEADER_SIZE};
use std::mem::MaybeUninit;
use std::num::NonZeroU32;
use std::sync::atomic::Ordering::Relaxed;

/// 256 KiB page size — balances metadata overhead against per-page
/// granularity.
pub const PAGE_SIZE: usize = 256 * 1024;

/// Allocation granule — every object size is rounded up to this.
pub const CELL_SIZE: usize = OBJECT_ALIGNMENT;

/// Largest payload that fits on a regular page. Anything bigger
/// goes to [`crate::space::LargeObjectSpace`].
pub const LARGE_OBJECT_THRESHOLD: usize = ((PAGE_SIZE - PAGE_HEADER_SIZE) / 2) & !(CELL_SIZE - 1);

/// Round `n` up to the next multiple of `align` (power-of-two
/// only).
#[inline]
pub const fn align_up(n: usize, align: usize) -> usize {
    (n + align - 1) & !(align - 1)
}

/// Which space currently owns the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
#[repr(u8)]
pub enum SpaceKind {
    /// Young generation from-space (mutator allocations land here).
    NewFrom = 0,
    /// Young generation to-space (scavenger evacuates into it).
    NewTo = 1,
    /// Old generation (survivors after promotion).
    Old = 2,
    /// Large object space (one large object per page).
    Large = 3,
    /// Young large object space: one young large object per page, kept in
    /// place by a scavenge that promotes it by moving the page to
    /// [`SpaceKind::Large`].
    NewLarge = 4,
}

/// Reserve one image word so the first cell never has a page-base offset.
/// Active counters live outside the run and need no resident prefix.
pub const PAGE_HEADER_SIZE: usize = CELL_SIZE;
/// Bytes available for objects per page.
pub const PAGE_PAYLOAD_SIZE: usize = PAGE_SIZE - PAGE_HEADER_SIZE;

const _: () = assert!(PAGE_SIZE.is_power_of_two());
const _: () = assert!(u32::MAX as usize / PAGE_SIZE < u16::MAX as usize);
const _: () = assert!(PAGE_HEADER_SIZE == 2 * size_of::<u32>());
const _: () = assert!(PAGE_HEADER_SIZE < PAGE_SIZE);

/// A bounded release candidate. Its backing page cannot be dropped while
/// the interval is in use. Only the completed sweep can prove it vacant.
pub(crate) struct DiscardRange<'p> {
    page: &'p Page,
    bytes: std::ops::Range<usize>,
}

impl DiscardRange<'_> {
    /// Preserve the exclusive end of the last cage page even at 4 GiB.
    pub(crate) fn cage_bytes(self) -> std::ops::Range<usize> {
        let base = self.page.cage_offset() as usize;
        base + self.bytes.start..base + self.bytes.end
    }
}

impl Page {
    /// Claim and initialize a contiguous region with a single header.
    pub fn new_spanning(space: SpaceKind, span_pages: u32) -> Option<Self> {
        Some(ReservedPage::spanning(span_pages)?.activate(space))
    }

    /// Claim and initialize one page.
    pub fn new(space: SpaceKind) -> Option<Self> {
        Self::new_spanning(space, 1)
    }

    /// Machine allocation windows use absolute byte addresses.
    #[inline]
    pub(crate) fn base_address(&self) -> usize {
        cage_base().addr() + self.cage_offset() as usize
    }

    /// Only physical release tests place canaries in the unallocated tail.
    #[cfg(test)]
    pub(crate) fn base_ptr(&self) -> *mut u8 {
        cage_base().wrapping_add(self.cage_offset() as usize)
    }

    /// Physical capacity belongs to the run, including all continuation pages.
    #[inline]
    pub fn span_bytes(&self) -> usize {
        self.span_pages() as usize * PAGE_SIZE
    }

    /// Bytes still available for bump allocation in this region.
    #[inline]
    pub fn bump_remaining(&self) -> usize {
        self.span_bytes()
            .saturating_sub(self.header().bump_cursor())
    }

    /// Bump-allocate `size` bytes, aligned to [`CELL_SIZE`].
    /// Returns the cage offset of the allocation, or `None` if
    /// the size is zero, unaligned, or exceeds the remaining space.
    #[inline]
    pub fn bump_alloc(&mut self, size: usize) -> Option<u32> {
        if size == 0 || !size.is_multiple_of(CELL_SIZE) {
            return None;
        }
        let base = self.cage_offset();
        let capacity = self.span_bytes();
        let h = self.header();
        let start = h.bump_cursor();
        let end = start.checked_add(size)?;
        if end > capacity {
            return None;
        }
        h.allocated_bytes
            .store((h.allocated_bytes() + size) as u32, Relaxed);
        h.bump_cursor.store(end as u32, Relaxed);
        Some(base + start as u32)
    }

    /// Account the initialized prefix once, including repeated inspections.
    pub(crate) fn publish_nursery_top(&self, start: usize, top: usize) {
        let base = self.base_address();
        assert!(start >= base + PAGE_HEADER_SIZE && start <= top && top <= base + PAGE_SIZE);
        let cursor = top - base;
        assert!(cursor.is_multiple_of(CELL_SIZE));
        let h = self.header();
        assert_eq!(h.space(), SpaceKind::NewFrom);
        let previous = h.bump_cursor();
        assert!((start - base..=cursor).contains(&previous));
        if previous != cursor {
            h.allocated_bytes
                .store((h.allocated_bytes() + (cursor - previous)) as u32, Relaxed);
            h.bump_cursor.store(cursor as u32, Relaxed);
        }
    }

    /// Charge a prefix reused from an existing free range.
    pub(crate) fn charge_reuse(&mut self, size: usize) {
        let h = self.header();
        let total = h.allocated_bytes() + size;
        assert!(total <= h.bump_cursor() - PAGE_HEADER_SIZE);
        h.allocated_bytes.store(total as u32, Relaxed);
    }

    /// Remove an unused buffer suffix from this page's charge.
    pub(crate) fn refund_tail(&mut self, size: usize) {
        let h = self.header();
        h.allocated_bytes.store(
            h.allocated_bytes()
                .checked_sub(size)
                .expect("unbooked tail") as u32,
            Relaxed,
        );
    }

    /// Cap the remaining bump space with one uncharged filler.
    pub(crate) fn retire_tail(&mut self) -> Option<(u32, usize)> {
        let range = VacantCells::unused(self)?;
        let offset = range.offset();
        let len = range.fill();
        self.header().bump_cursor.store(PAGE_SIZE as u32, Relaxed);
        Some((offset, len))
    }

    pub(crate) fn begin_sweep(&mut self) {
        let h = self.header();
        h.allocated_bytes
            .store((h.live_bytes().min(h.allocated_bytes())) as u32, Relaxed);
    }

    /// Return the previous charge for the space's aggregate accounting.
    pub(crate) fn finish_sweep(&mut self, end: usize, bytes: usize) -> usize {
        let h = self.header();
        assert!(
            (PAGE_HEADER_SIZE..=h.bump_cursor()).contains(&end) && end.is_multiple_of(CELL_SIZE)
        );
        assert!(bytes <= end - PAGE_HEADER_SIZE);
        let previous = h.allocated_bytes();
        h.allocated_bytes.store(bytes as u32, Relaxed);
        h.bump_cursor.store(end as u32, Relaxed);
        previous
    }

    pub(crate) fn reset_live_bytes(&mut self) {
        self.header().live_bytes.store(0, Relaxed);
    }

    pub(crate) fn mark_survivors(&mut self) {
        let h = self.header();
        let cursor = h.bump_cursor();
        assert!(cursor <= PAGE_SIZE);
        h.age_mark.store((cursor / CELL_SIZE) as u16, Relaxed);
    }

    /// Candidate for physical release. No committed cell straddles
    /// the cursor, and no page metadata is included even on an empty page.
    pub(crate) fn unused_suffix(&self) -> DiscardRange<'_> {
        let start = self.header().bump_cursor();
        let limit = self.span_bytes();
        assert!((PAGE_HEADER_SIZE..=limit).contains(&start) && start.is_multiple_of(CELL_SIZE));
        DiscardRange {
            page: self,
            bytes: if start == PAGE_HEADER_SIZE {
                0..limit
            } else {
                start..limit
            },
        }
    }

    /// Preserve the walkable filler header even when its payload is discarded.
    pub(crate) fn filler_payload(&self, offset: u32, size: usize) -> DiscardRange<'_> {
        DiscardRange {
            page: self,
            bytes: extent::filler_payload(self, offset, size),
        }
    }

    /// Consume the allocator's proof that the range is vacant. The page
    /// cannot be supplied independently of the range it owns.
    #[inline]
    pub(crate) fn cap_old_range(vacant: crate::space::VacantRange<'_>) {
        VacantCells::claimed(vacant).fill();
    }

    /// Reset the bump cursor — called by the scavenger when the
    /// page is recycled into a fresh to-space.
    ///
    /// ```compile_fail,E0502
    /// let mut page = otter_gc::Page::new(otter_gc::SpaceKind::Old).unwrap();
    /// let header = page.header();
    /// page.reset_bump();
    /// println!("{}", header.bump_cursor());
    /// ```
    pub fn reset_bump(&mut self) {
        let header = self.header();
        header.bump_cursor.store(PAGE_HEADER_SIZE as u32, Relaxed);
        header.allocated_bytes.store(0, Relaxed);
        header.live_bytes.store(0, Relaxed);
        header
            .age_mark
            .store((PAGE_HEADER_SIZE / CELL_SIZE) as u16, Relaxed);
    }

    /// Reassign the page's owning space.
    pub fn set_space(&mut self, space: SpaceKind) {
        self.header().space.store(space as u16, Relaxed);
    }
}

/// One exclusive grant for a fixed header, its body and typed tail.
/// Evacuation selects the complete record from the registered body type.
pub(crate) struct FreshCell<'a, T = (), W = MaybeUninit<u8>> {
    vacancy: Vacancy<'a>,
    extra: u32,
    layout: std::marker::PhantomData<&'a mut (T, W)>,
}

impl<'a, T: crate::SafeTraceable, W: crate::heap::TailSlot> FreshCell<'a, T, W> {
    /// Initialize the complete body before issuing a typed identity.
    #[inline(always)]
    pub(crate) fn install(
        self,
        header: GcHeader,
        value: T,
        read: crate::heap::InitRead<'_>,
        initialize: impl crate::heap::Initialize<T, Slot = W>,
    ) -> Installed<'a, T, W> {
        let mut installed = self.vacancy.place(self.extra as usize, header, value);
        installed.owner.initialize(read, initialize);
        installed
    }
}

const _: () = assert!(size_of::<FreshCell<'_>>() == 12);

/// A copyable pin for a live header. It cannot issue a payload borrow.
/// Installation and phase-bound visits are the only sources of these pins.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub(crate) struct HeaderPin<'a> {
    site: NonZeroU32,
    pin: std::marker::PhantomData<(&'a GcHeader, *mut ())>,
}

impl HeaderPin<'_> {
    #[inline(always)]
    pub(crate) fn site(self) -> NonZeroU32 {
        self.site
    }
    #[inline(always)]
    pub(crate) fn raw(self) -> RawGc {
        RawGc(self.site.get())
    }
}

impl<'a> crate::trace::TraceBody<'a> {
    #[inline(always)]
    pub(crate) fn header_pin(&self) -> HeaderPin<'a> {
        HeaderPin {
            site: self.site(),
            pin: std::marker::PhantomData,
        }
    }
}

/// Only a successful typed initializer produces this proof.
pub(crate) struct Installed<'a, T, W> {
    site: NonZeroU32,
    owner: crate::trace::PayloadOwner<'a, T, W>,
}
impl<'a, T, W: crate::heap::TailSlot> Installed<'a, T, W> {
    pub(crate) fn offset(&self) -> u32 {
        self.site.get()
    }
    pub(crate) fn into_parts(
        self,
    ) -> (
        &'a PageHeader,
        &'a GcHeader,
        &'a mut T,
        crate::heap::BirthWords<'a>,
    ) {
        let page = PageHeader::for_installed(&self);
        let (header, payload, tail) = self.owner.publish();
        (page, header, payload, W::trace_words(tail))
    }
}

impl<'a> FreshCell<'a> {
    #[inline(always)]
    pub(crate) fn into_vacancy(self) -> Vacancy<'a> {
        self.vacancy
    }

    /// The move consumes the reservation. The source and target have the
    /// same aligned extent, including any unused final scalar.
    #[inline(always)]
    pub(crate) fn destination<T, W: crate::heap::TailSlot>(
        self,
        extra: usize,
    ) -> Bank<'a, MaybeUninit<Prefix<MaybeUninit<T>>>, W> {
        debug_assert_eq!(self.extra as usize, fixed_bytes::<T>() + extra);
        self.vacancy.project(extra)
    }
}

/// One initialized header with its region-relative position and aligned size.
pub(crate) struct PageCell<'a> {
    pin: HeaderPin<'a>,
    offset: u32,
    aligned: u32,
}

const _: () = assert!(size_of::<Option<PageCell<'_>>>() == 12);

impl PageCell<'_> {
    #[inline(always)]
    pub(crate) fn site(&self) -> RawGc {
        self.pin.raw()
    }

    #[inline(always)]
    pub(crate) fn header(&self) -> &GcHeader {
        self.pin.header()
    }

    #[inline(always)]
    pub(crate) fn offset(&self) -> usize {
        self.offset as usize
    }

    #[inline(always)]
    pub(crate) fn aligned(&self) -> usize {
        self.aligned as usize
    }
}

/// A walk stops at the published cursor, including for multi-page regions.
pub(crate) struct PageCells<'a> {
    base: u32,
    pub(crate) metadata: &'a PageHeader,
    remaining: PublishedCells,
}

impl<'a> PageCells<'a> {
    /// A bare page may contain uninitialized buffer reservations.
    /// Only a synchronized walk can lend its published prefix.
    #[inline]
    pub(crate) fn published(grant: crate::heap::walk::PublishedPage<'a>) -> Self {
        let page = grant.page();
        let base = page.cage_offset();
        let metadata = page.header();
        Self {
            base,
            metadata,
            remaining: PublishedCells::new(
                metadata.bump_cursor(),
                page.span_pages() as usize * PAGE_SIZE,
            ),
        }
    }

    /// Page identity retained from the owning grant, including after restore.
    pub(crate) fn cage_offset(&self) -> u32 {
        self.base
    }

    pub(crate) fn limit(&self) -> usize {
        self.remaining.limit()
    }

    /// Seek only to the hook recorded by the originating page. Reuse the
    /// ordinary cursor's checked extent and header projection.
    pub(crate) fn sever(slot: crate::heap_image::SeverSlot<'a>) -> PageCell<'a> {
        let (placed, offset) = slot.into_parts();
        let mut cells = Self::published(crate::heap::walk::PublishedPage::restored(placed));
        cells.remaining.seek_sever(offset);
        cells.next().expect("recorded hook before page end")
    }

    /// Only the winning worker owns the borrow of this retired slot.
    pub(crate) fn claimed_old_page(claim: crate::heap::SweepClaim<'a>) -> Self {
        let (base, metadata) = PageHeader::claimed(claim);
        debug_assert_eq!(metadata.space(), SpaceKind::Old);
        Self {
            base,
            metadata,
            remaining: PublishedCells::new(metadata.bump_cursor(), PAGE_SIZE),
        }
    }
}

impl<'a> Iterator for PageCells<'a> {
    type Item = PageCell<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let offset = self.remaining.offset()?;
        const _: () = assert!(CELL_SIZE >= size_of::<GcHeader>());
        // The page stays mapped for the whole walk. A nonempty remainder
        // contains at least one aligned header, even at the end of the cage.
        let offset = u32::try_from(offset).expect("published offset");
        let pin = HeaderPin {
            site: NonZeroU32::new(self.base.checked_add(offset).expect("cell outside cage"))
                .expect("reserved page zero"),
            pin: std::marker::PhantomData,
        };
        let aligned = self.remaining.advance(pin.header().size_bytes() as usize);
        Some(PageCell {
            pin,
            offset,
            aligned: u32::try_from(aligned).expect("cell fits in cage"),
        })
    }
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let h = self.header();
        f.debug_struct("Page")
            .field("cage_offset", &format_args!("0x{:x}", self.cage_offset()))
            .field("space", &h.space())
            .field("bump_cursor", &h.bump_cursor)
            .field("allocated_bytes", &h.allocated_bytes)
            .field("age_mark", &h.age_mark())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compressed::{CAGE_TEST_LOCK, Cage};

    fn ensure_cage() {
        let _ = Cage::ensure_default();
    }

    #[test]
    fn published_cells_stop_at_the_snapshot_and_reject_invalid_extents() {
        let end = PAGE_HEADER_SIZE + 3 * CELL_SIZE;
        let mut walk = PublishedCells::new(end, PAGE_SIZE);
        assert_eq!(walk.advance(CELL_SIZE + 1), 2 * CELL_SIZE);
        assert_eq!(walk.offset(), Some(end - CELL_SIZE));
        for invalid in [0, size_of::<GcHeader>() - 1, CELL_SIZE + 1, usize::MAX] {
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| walk.advance(invalid)))
                    .is_err()
            );
            assert_eq!(walk.offset(), Some(end - CELL_SIZE));
        }
        assert_eq!(walk.advance(CELL_SIZE), CELL_SIZE);
        assert_eq!(walk.offset(), None);
        for limit in [PAGE_HEADER_SIZE - 1, end - 1, PAGE_SIZE + CELL_SIZE] {
            assert!(std::panic::catch_unwind(|| PublishedCells::new(limit, PAGE_SIZE)).is_err());
        }
    }

    #[test]
    fn header_size_fits() {
        const { assert!(PAGE_HEADER_SIZE < PAGE_SIZE) };
        const { assert!(PAGE_HEADER_SIZE.is_multiple_of(OBJECT_ALIGNMENT)) };
        const { assert!(PAGE_PAYLOAD_SIZE > 100_000) };
    }

    #[test]
    fn spanning_page_transfers_one_claim_between_threads() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let page = Page::new_spanning(SpaceKind::Old, 3).unwrap();
        let offset = page.cage_offset();
        let address = page.base_address();
        std::thread::spawn(move || {
            let mut page = page;
            assert_eq!(page.base_address(), address);
            assert_eq!(page.span_pages(), 3);
            for index in 0..3 {
                assert!(!Cage::is_free_page(offset + index * PAGE_SIZE as u32));
            }
            assert_eq!(
                page.bump_alloc(PAGE_SIZE * 2),
                Some(offset + PAGE_HEADER_SIZE as u32)
            );
            assert!(page.bump_alloc(PAGE_SIZE).is_none());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn empty_run_can_release_its_first_physical_page() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut page = Page::new_spanning(SpaceKind::Large, 2).unwrap();
        let base = page.cage_offset() as usize;
        let whole = base..base + 2 * PAGE_SIZE;
        assert_eq!(page.unused_suffix().cage_bytes(), whole);
        page.bump_alloc(PAGE_SIZE).unwrap();
        assert_eq!(
            page.unused_suffix().bytes.start,
            PAGE_HEADER_SIZE + PAGE_SIZE
        );
        page.reset_bump();
        assert_eq!(page.unused_suffix().cage_bytes(), whole);
        assert_eq!(page.header().space(), SpaceKind::Large);
    }

    #[test]
    fn page_alloc_and_bump() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut p = Page::new(SpaceKind::NewFrom).expect("page");
        let off1 = p.bump_alloc(64).expect("bump 1");
        let off2 = p.bump_alloc(64).expect("bump 2");
        assert!(off2 > off1);
        assert!(off1 >= p.cage_offset() + PAGE_HEADER_SIZE as u32);
    }

    #[test]
    fn rejected_bumps_do_not_change_page_accounting() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut page = Page::new(SpaceKind::NewTo).expect("page");
        let first = page.bump_alloc(CELL_SIZE).unwrap();
        for size in [0, CELL_SIZE - 1, PAGE_SIZE, usize::MAX & !(CELL_SIZE - 1)] {
            assert_eq!(page.bump_alloc(size), None);
            assert_eq!(page.header().allocated_bytes(), CELL_SIZE);
            assert_eq!(page.header().bump_cursor(), PAGE_HEADER_SIZE + CELL_SIZE);
        }
        assert_eq!(page.bump_alloc(CELL_SIZE), Some(first + CELL_SIZE as u32));
        page.reset_bump();
        assert_eq!(page.bump_alloc(CELL_SIZE), Some(first));
    }

    #[test]
    fn full_nursery_age_fits_and_remains_distinct_from_an_empty_page() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut page = Page::new(SpaceKind::NewFrom).unwrap();
        let other = Page::new(SpaceKind::NewFrom).unwrap();
        let first = page.bump_alloc(PAGE_PAYLOAD_SIZE).unwrap();
        page.mark_survivors();
        assert_eq!(page.header().age_mark(), PAGE_SIZE);
        assert_eq!(other.header().age_mark(), PAGE_HEADER_SIZE);
        assert!(
            page.header()
                .survived(RawGc(first + (PAGE_PAYLOAD_SIZE - CELL_SIZE) as u32))
        );
        assert_eq!(page.unused_suffix().bytes, PAGE_SIZE..PAGE_SIZE);
    }

    #[test]
    fn vacancy_bounds_preserve_the_header_and_reject_unpublished_bytes() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut page = Page::new(SpaceKind::Old).unwrap();
        let size = 3 * CELL_SIZE;
        let offset = page.bump_alloc(size).unwrap();
        let payload = page.filler_payload(offset, size);
        let tail = page.unused_suffix();
        assert_eq!(payload.bytes.start, PAGE_HEADER_SIZE + HEADER_SIZE);
        assert_eq!(payload.bytes.end, tail.bytes.start);
        assert_eq!(tail.bytes.len(), PAGE_PAYLOAD_SIZE - size);
        for (start, bytes) in [
            (page.cage_offset(), size),
            (offset + 1, CELL_SIZE),
            (offset, size - 1),
            (offset, size + CELL_SIZE),
            (offset, usize::MAX),
        ] {
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    page.filler_payload(start, bytes)
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn nursery_reuse_resets_age_and_keeps_the_run() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut page = Page::new(SpaceKind::NewTo).unwrap();
        let base = page.cage_offset();
        page.bump_alloc(CELL_SIZE).unwrap();
        page.mark_survivors();
        page.set_space(SpaceKind::NewFrom);
        assert_eq!(page.header().space(), SpaceKind::NewFrom);
        assert_eq!(page.header().age_mark(), PAGE_HEADER_SIZE + CELL_SIZE);
        page.reset_bump();
        assert_eq!(page.header().age_mark(), PAGE_HEADER_SIZE);
        assert_eq!(page.bump_remaining(), PAGE_PAYLOAD_SIZE);
        assert_eq!(page.cage_offset(), base);
    }

    #[test]
    fn reserved_page_transfers_its_claim_to_the_live_page() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let reserved = ReservedPage::reserve_many(1).unwrap().pop().unwrap();
        let offset = reserved.cage_offset();
        assert!(!Cage::is_free_page(offset));
        let page = reserved.activate(SpaceKind::Old);
        assert_eq!(page.cage_offset(), offset);
        assert!(!Cage::is_free_page(offset));
    }
}
