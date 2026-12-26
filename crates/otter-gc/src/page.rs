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
//! │  PageHeader                                │     (cage offset == cage_offset)
//! │   - space_kind, flags, bump_cursor         │
//! │   - allocated_bytes / live_bytes           │
//! │   - age_mark (scavenger promotion)         │
//! │   - card-table bitmap (1 bit per 512 B)    │
//! │   - free-list head (old-space)             │
//! ├────────────────────────────────────────────┤  ← payload_start
//! │  Object 1 (GcHeader + payload)             │
//! │  Object 2 (GcHeader + payload)             │
//! │  …                                         │
//! └────────────────────────────────────────────┘
//! ```
//!
//! # Contents
//!
//! - [`PAGE_SIZE`] / [`CARD_SIZE`] / [`CARDS_PER_PAGE`] —
//!   layout constants.
//! - [`SpaceKind`] — which space currently owns the page.
//! - [`PageFlags`] — per-page bitfield (swept, evacuation
//!   candidate, has-pinned, …).
//! - [`PageCells`] — bounded scan of a published page payload.
//! - [`PageHeader`] — the metadata block at the page base.
//! - [`Page`] — owning handle that returns the cage page on `Drop`.
//! - [`ReservedPage`] — an owned slot initialized only when attached to a space.
//!
//! # Invariants
//!
//! - Only initialized pages expose a header. Each owns a single cage run.
//! - Header mutation requires an exclusive page borrow. Initializing a fresh
//!   or reserved page writes a complete header before borrowing it.
//! - Page size is power-of-two so `page_base_of` is a single
//!   bitmask op.
//! - `bump_cursor` is byte offset from page base; objects live in
//!   `[PAGE_HEADER_SIZE, bump_cursor)`.
//! - Card-table bitmap covers exactly `PAGE_SIZE / CARD_SIZE` cards;
//!   bit `i` set means cards `[i * CARD_SIZE, (i+1) * CARD_SIZE)` are
//!   dirty.
//! - The header fits in `PAGE_HEADER_SIZE` bytes and is multiple
//!   of [`crate::OBJECT_ALIGNMENT`] so the first payload byte is
//!   aligned.
//!
//! # See also
//!
//! - [`crate::compressed`] — cage backing the page.
//! - GC architecture plan §2.3, §6 (page shape).

use crate::OBJECT_ALIGNMENT;
use crate::compressed::{Cage, CagePage, cage_base};
use crate::header::GcHeader;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// 256 KiB page size — balances metadata overhead against per-page
/// granularity.
pub const PAGE_SIZE: usize = 256 * 1024;

/// Card size: 512 B per card. Card-table bitmap covers
/// `PAGE_SIZE / CARD_SIZE` = 512 cards per page.
pub const CARD_SIZE: usize = 512;

/// Cards per page (power-of-two) — 512 entries → 64 bytes of
/// bitmap.
pub const CARDS_PER_PAGE: usize = PAGE_SIZE / CARD_SIZE;

/// Card-table bitmap byte length.
pub const CARD_BITMAP_BYTES: usize = CARDS_PER_PAGE / 8;

/// Allocation granule — every object size is rounded up to this.
pub const CELL_SIZE: usize = OBJECT_ALIGNMENT;

/// Largest payload that fits on a regular page. Anything bigger
/// goes to [`crate::space::LargeObjectSpace`].
pub const LARGE_OBJECT_THRESHOLD: usize = (PAGE_SIZE - PAGE_HEADER_SIZE) / 2;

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

/// Per-page flag bitfield.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageFlags(u32);

impl PageFlags {
    /// Page has been swept since the last marking cycle.
    pub const SWEPT: Self = Self(1 << 0);
    /// Page has been chosen for evacuation by a future compactor.
    pub const EVACUATION_CANDIDATE: Self = Self(1 << 1);
    /// Page contains at least one pinned object.
    pub const HAS_PINNED: Self = Self(1 << 2);

    /// Empty flag set.
    pub const fn empty() -> Self {
        Self(0)
    }
    /// Returns the raw u32 form.
    pub const fn bits(self) -> u32 {
        self.0
    }
    /// Containment test.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
    /// Set bits in `other`.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }
    /// Clear bits in `other`.
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }
}

/// Metadata block stored at the start of every page.
#[repr(C)]
pub struct PageHeader {
    /// Space owning the page.
    pub space: SpaceKind,
    /// Per-page flags.
    pub flags: PageFlags,
    /// Bump-allocation cursor (byte offset from page base).
    bump_cursor: AtomicUsize,
    /// Total allocated bytes in this page's payload area.
    allocated_bytes: AtomicUsize,
    /// Bytes covered by live objects after the most recent mark
    /// phase. Cleared at sweep start, accumulated during mark.
    live_bytes: AtomicUsize,
    /// Young-generation age mark (byte offset from the page base). Objects
    /// below it were copied here by the previous scavenge, so they have
    /// already survived once and are promoted when they survive again.
    /// Objects the mutator allocates afterwards sit above it and are copied
    /// to to-space first. It equals `PAGE_HEADER_SIZE` on a page without
    /// survivors.
    pub age_mark: usize,
    /// Compressed offset of this page's base inside the cage. Used
    /// by [`Page::cage_offset`] without touching the cage mutex.
    pub cage_offset: u32,
    /// Consecutive cage pages this region owns. `1` for an ordinary page;
    /// a large-object region spans as many as its single body needs, a
    /// variable-sized chunk rather than a fixed page. Bump allocation and the
    /// object walk both bound themselves by `span_pages * PAGE_SIZE`.
    pub span_pages: u32,
    /// Card-table bitmap — 1 bit per [`CARD_SIZE`]-byte card. Bit
    /// set ⇒ card may contain old→young pointers (generational
    /// remembered set).
    pub card_bitmap: [u8; CARD_BITMAP_BYTES],
}

impl PageHeader {
    fn new(space: SpaceKind, cage_offset: u32, span_pages: u32) -> Self {
        Self {
            space,
            flags: PageFlags::empty(),
            bump_cursor: AtomicUsize::new(PAGE_HEADER_SIZE),
            allocated_bytes: AtomicUsize::new(0),
            live_bytes: AtomicUsize::new(0),
            age_mark: PAGE_HEADER_SIZE,
            cage_offset,
            span_pages,
            card_bitmap: [0; CARD_BITMAP_BYTES],
        }
    }

    // These counters share the page with concurrent readers. Only markers
    // have multiple writers. Phase handoff, not counter reads, synchronizes
    // access to the cell contents.
    /// Published end of the cell area relative to the page base.
    #[inline]
    pub fn bump_cursor(&self) -> usize {
        self.bump_cursor.load(Relaxed)
    }

    /// Bytes currently charged to allocation.
    #[inline]
    pub fn allocated_bytes(&self) -> usize {
        self.allocated_bytes.load(Relaxed)
    }

    /// Marked bytes accumulated across marker workers.
    #[inline]
    pub fn live_bytes(&self) -> usize {
        self.live_bytes.load(Relaxed)
    }

    /// Bytes this region spans in total.
    pub const fn span_bytes(&self) -> usize {
        self.span_pages as usize * PAGE_SIZE
    }

    /// Bytes still available for bump allocation in this region.
    pub fn bump_remaining(&self) -> usize {
        self.span_bytes().saturating_sub(self.bump_cursor())
    }

    /// Mark the card containing `byte_offset` as dirty.
    #[inline]
    pub fn mark_card(&mut self, byte_offset: usize) {
        debug_assert!(byte_offset < PAGE_SIZE);
        let card = byte_offset / CARD_SIZE;
        self.card_bitmap[card / 8] |= 1u8 << (card % 8);
    }

    /// Test the dirty bit for a given byte offset.
    #[inline]
    pub fn is_card_dirty(&self, byte_offset: usize) -> bool {
        debug_assert!(byte_offset < PAGE_SIZE);
        let card = byte_offset / CARD_SIZE;
        self.card_bitmap[card / 8] & (1u8 << (card % 8)) != 0
    }

    /// Drop all card-table bits.
    #[inline]
    pub fn clear_cards(&mut self) {
        self.card_bitmap = [0u8; CARD_BITMAP_BYTES];
    }

    /// Iterate through every dirty card on this page, calling
    /// `visitor(card_index, byte_offset_start)` for each.
    pub fn for_each_dirty_card<F: FnMut(usize, usize)>(&self, mut visitor: F) {
        for (byte_idx, &byte) in self.card_bitmap.iter().enumerate() {
            if byte == 0 {
                continue;
            }
            for bit in 0..8 {
                if byte & (1 << bit) != 0 {
                    let card = byte_idx * 8 + bit;
                    visitor(card, card * CARD_SIZE);
                }
            }
        }
    }
}

/// Page header size, rounded up to the cell-alignment boundary so
/// the first payload byte is aligned.
pub const PAGE_HEADER_SIZE: usize = align_up(std::mem::size_of::<PageHeader>(), OBJECT_ALIGNMENT);
/// Bytes available for objects per page.
pub const PAGE_PAYLOAD_SIZE: usize = PAGE_SIZE - PAGE_HEADER_SIZE;

const _: () = assert!(PAGE_SIZE.is_power_of_two());
const _: () = assert!(CARD_SIZE.is_power_of_two());
const _: () = assert!(CARD_BITMAP_BYTES > 0);
const _: () = assert!(PAGE_HEADER_SIZE < PAGE_SIZE);

/// Owning handle to a cage page. Drops the page back to the cage
/// free-list when the value goes out of scope.
pub struct Page {
    run: CagePage,
    // A heap may move between threads, but shared header access across
    // threads requires the collector's phase-specific synchronization.
    exclusive: std::marker::PhantomData<std::cell::Cell<()>>,
}

impl Page {
    /// Claim and initialize a contiguous region with a single header.
    pub fn new_spanning(space: SpaceKind, span_pages: u32) -> Option<Self> {
        let run = Cage::alloc_contiguous_pages(span_pages)?;
        Some(Self::initialize(run, space))
    }

    /// Claim and initialize one page.
    pub fn new(space: SpaceKind) -> Option<Self> {
        Self::new_spanning(space, 1)
    }

    fn initialize(run: CagePage, space: SpaceKind) -> Self {
        let header = PageHeader::new(space, run.offset(), run.count());
        let page = Self {
            run,
            exclusive: std::marker::PhantomData,
        };
        // SAFETY: the owned run is exclusive and aligned. Write before any header borrow.
        unsafe { page.base_ptr().cast::<PageHeader>().write(header) };
        page
    }

    /// Returns the page-base pointer.
    #[inline]
    pub fn base_ptr(&self) -> *mut u8 {
        cage_base().wrapping_add(self.run.offset() as usize)
    }

    /// Returns the cage offset of the page base.
    #[inline]
    pub fn cage_offset(&self) -> u32 {
        self.run.offset()
    }

    /// Consecutive cage pages this region owns.
    #[inline]
    pub fn span_pages(&self) -> u32 {
        self.run.count()
    }

    /// Shared header reference.
    #[inline]
    pub fn header(&self) -> &PageHeader {
        // SAFETY: `self.base_ptr()` is a valid initialised page header.
        unsafe { &*(self.base_ptr() as *const PageHeader) }
    }

    /// Mutating the header excludes all other page borrows.
    #[inline]
    fn header_mut(&mut self) -> &mut PageHeader {
        // SAFETY: this live page owns its initialized header exclusively.
        unsafe { &mut *self.base_ptr().cast::<PageHeader>() }
    }

    /// Mark a byte offset within the page as a dirty card.
    #[inline]
    pub fn mark_card(&mut self, byte_offset: usize) {
        self.header_mut().mark_card(byte_offset);
    }

    /// Bump-allocate `size` bytes, aligned to [`CELL_SIZE`].
    /// Returns the cage offset of the allocation, or `None` if
    /// the size is zero, unaligned, or exceeds the remaining space.
    #[inline]
    pub fn bump_alloc(&mut self, size: usize) -> Option<u32> {
        if size == 0 || !size.is_multiple_of(CELL_SIZE) {
            return None;
        }
        let base = self.run.offset();
        let capacity = self.run.count() as usize * PAGE_SIZE;
        let h = self.header();
        let start = h.bump_cursor();
        let end = start.checked_add(size)?;
        if end > capacity {
            return None;
        }
        h.allocated_bytes.store(h.allocated_bytes() + size, Relaxed);
        h.bump_cursor.store(end, Relaxed);
        Some(base + start as u32)
    }

    /// Account the initialized prefix once, including repeated inspections.
    pub(crate) fn publish_nursery_top(&self, start: usize, top: usize) {
        let base = self.base_ptr() as usize;
        assert!(start >= base + PAGE_HEADER_SIZE && start <= top && top <= base + PAGE_SIZE);
        let cursor = top - base;
        assert!(cursor.is_multiple_of(CELL_SIZE));
        let h = self.header();
        assert_eq!(h.space, SpaceKind::NewFrom);
        let previous = h.bump_cursor();
        assert!((start - base..=cursor).contains(&previous));
        if previous != cursor {
            h.allocated_bytes
                .store(h.allocated_bytes() + (cursor - previous), Relaxed);
            h.bump_cursor.store(cursor, Relaxed);
        }
    }

    /// Charge a prefix reused from an existing free range.
    pub(crate) fn charge_reuse(&mut self, size: usize) {
        let h = self.header();
        let total = h.allocated_bytes() + size;
        assert!(total <= h.bump_cursor() - PAGE_HEADER_SIZE);
        h.allocated_bytes.store(total, Relaxed);
    }

    /// Remove an unused buffer suffix from this page's charge.
    pub(crate) fn refund_tail(&mut self, size: usize) {
        let h = self.header();
        h.allocated_bytes.store(
            h.allocated_bytes()
                .checked_sub(size)
                .expect("unbooked tail"),
            Relaxed,
        );
    }

    /// Cap the remaining bump space with one uncharged filler.
    pub(crate) fn retire_tail(&mut self) -> Option<(u32, usize)> {
        assert_eq!(self.span_pages(), 1);
        let h = self.header();
        let size = h.bump_remaining();
        if size == 0 {
            return None;
        }
        let offset = self.cage_offset() + h.bump_cursor() as u32;
        h.bump_cursor.store(PAGE_SIZE, Relaxed);
        // SAFETY: the page owner just reserved this unused suffix.
        unsafe { self.write_filler(offset, size) };
        Some((offset, size))
    }

    pub(crate) fn begin_sweep(&mut self) {
        let h = self.header();
        h.allocated_bytes
            .store(h.live_bytes().min(h.allocated_bytes()), Relaxed);
    }

    /// Return the previous charge for the space's aggregate accounting.
    pub(crate) fn finish_sweep(&mut self, end: usize, bytes: usize) -> usize {
        let h = self.header();
        assert!(
            (PAGE_HEADER_SIZE..=h.bump_cursor()).contains(&end) && end.is_multiple_of(CELL_SIZE)
        );
        assert!(bytes <= end - PAGE_HEADER_SIZE);
        let previous = h.allocated_bytes();
        h.allocated_bytes.store(bytes, Relaxed);
        h.bump_cursor.store(end, Relaxed);
        previous
    }

    pub(crate) fn reset_live_bytes(&mut self) {
        self.header().live_bytes.store(0, Relaxed);
    }

    /// # Safety
    /// The marked header belongs to a live page of this marking cycle.
    pub(crate) unsafe fn account_live(header: *const GcHeader) -> usize {
        // SAFETY: marking pins the page and the initialized header.
        let (page, size) = unsafe {
            (
                &*Self::page_base_of(header.cast()).cast::<PageHeader>(),
                (*header).size_bytes() as usize,
            )
        };
        page.live_bytes.fetch_add(size, Relaxed);
        size
    }

    pub(crate) fn mark_survivors(&mut self) {
        let h = self.header_mut();
        h.age_mark = h.bump_cursor();
    }

    pub(crate) fn rebase_image(&mut self) {
        let offset = self.cage_offset();
        self.header_mut().cage_offset = offset;
    }

    /// Cap a free range inside the published payload of this page.
    ///
    /// # Safety
    /// The range is exclusively owned by the allocator and contains no live cell.
    #[inline]
    pub(crate) unsafe fn write_filler(&self, offset: u32, size: usize) {
        let start = offset
            .checked_sub(self.cage_offset())
            .expect("range before page") as usize;
        assert!(start >= PAGE_HEADER_SIZE && start.is_multiple_of(CELL_SIZE));
        assert!(size >= size_of::<GcHeader>() && size.is_multiple_of(CELL_SIZE));
        let limit = self.header().bump_cursor();
        assert!(limit <= PAGE_SIZE && start <= limit && size <= limit - start);
        // SAFETY: the checked range fits in the page and belongs to the caller.
        unsafe {
            self.base_ptr()
                .add(start)
                .cast::<GcHeader>()
                .write(GcHeader::new_free(size as u32))
        };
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
        let header = self.header_mut();
        header.bump_cursor.store(PAGE_HEADER_SIZE, Relaxed);
        header.allocated_bytes.store(0, Relaxed);
        header.live_bytes.store(0, Relaxed);
        header.age_mark = PAGE_HEADER_SIZE;
        header.clear_cards();
    }

    /// Reassign the page's owning space.
    pub fn set_space(&mut self, space: SpaceKind) {
        self.header_mut().space = space;
    }

    /// # Safety
    /// Every cell up to the cursor must be initialized and remain live
    /// for the walk. Only the header is borrowed, never the payload.
    pub(crate) unsafe fn cells(&self) -> PageCells<'_> {
        // SAFETY: this page owns the mapping and the caller guarantees the cells.
        unsafe {
            PageCells::new(
                self.base_ptr(),
                self.header(),
                self.span_pages() as usize * PAGE_SIZE,
            )
        }
    }

    /// Return the page-base pointer that a header pointer
    /// belongs to (O(1) bitmask).
    #[inline]
    pub fn page_base_of(ptr: *const u8) -> *mut u8 {
        ptr.map_addr(|addr| addr & !(PAGE_SIZE - 1)).cast_mut()
    }

    /// The space owning the page that contains `ptr`, read without forming
    /// a reference to its header: during a parallel scavenge another thread
    /// may be bumping that page.
    ///
    /// # Safety
    ///
    /// `ptr` must point inside a live cage page.
    #[inline]
    pub unsafe fn space_of(ptr: *const u8) -> SpaceKind {
        let base = Self::page_base_of(ptr).cast::<PageHeader>();
        // SAFETY: caller guarantees a live page; `space` is written only
        // outside a scavenge.
        unsafe { std::ptr::addr_of!((*base).space).read() }
    }

    /// The young-generation age mark of the page that contains `ptr`.
    ///
    /// # Safety
    ///
    /// `ptr` must point inside a live from-space page during a scavenge.
    #[inline]
    pub unsafe fn age_mark_of(ptr: *const u8) -> usize {
        let base = Self::page_base_of(ptr).cast::<PageHeader>();
        // SAFETY: caller contract; from-space headers are not written during
        // a scavenge.
        unsafe { std::ptr::addr_of!((*base).age_mark).read() }
    }
}

/// One initialized header with its region-relative position and aligned size.
pub(crate) struct PageCell<'a> {
    ptr: *mut GcHeader,
    pub(crate) header: &'a GcHeader,
    pub(crate) offset: usize,
    pub(crate) aligned: usize,
}

impl PageCell<'_> {
    /// Only the tracing and disposal ABIs require the original pointer.
    pub(crate) fn as_ptr(&self) -> *mut GcHeader {
        self.ptr
    }

    pub(crate) fn payload(&self) -> *const u8 {
        self.ptr.wrapping_add(1).cast()
    }
}

/// A walk stops at the published cursor, including for multi-page regions.
pub(crate) struct PageCells<'a> {
    base: *mut u8,
    pub(crate) metadata: &'a PageHeader,
    next: usize,
    limit: usize,
}

impl<'a> PageCells<'a> {
    /// # Safety
    /// Base and metadata describe the same live mapping of capacity bytes.
    /// Each header reached by its predecessor's aligned size is initialized
    /// and remains valid for the duration of its borrow.
    unsafe fn new(base: *mut u8, metadata: &'a PageHeader, capacity: usize) -> Self {
        let limit = metadata.bump_cursor();
        assert!((PAGE_HEADER_SIZE..=capacity).contains(&limit) && limit.is_multiple_of(CELL_SIZE));
        Self {
            base,
            metadata,
            next: PAGE_HEADER_SIZE,
            limit,
        }
    }

    /// # Safety
    /// The caller has claimed a live single-page old region with initialized
    /// cells. It stays closed to allocation and reclamation throughout `'a`.
    pub(crate) unsafe fn claimed_old_page(offset: u32) -> Self {
        let base = cage_base().wrapping_add(offset as usize);
        // SAFETY: the sweep pins this page and its metadata until application.
        let metadata = unsafe { &*base.cast::<PageHeader>() };
        debug_assert_eq!(metadata.space, SpaceKind::Old);
        debug_assert_eq!(metadata.cage_offset, offset);
        // SAFETY: the exclusive sweep claim keeps the region walkable.
        unsafe { Self::new(base, metadata, PAGE_SIZE) }
    }
}

impl<'a> Iterator for PageCells<'a> {
    type Item = PageCell<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let offset = self.next;
        if offset == self.limit {
            return None;
        }
        const _: () = assert!(CELL_SIZE >= size_of::<GcHeader>());
        let ptr = self.base.wrapping_add(offset).cast::<GcHeader>();
        // SAFETY: both offsets are cell-aligned and at least one full cell
        // remains. The walk contract guarantees an initialized header here.
        let header = unsafe { &*ptr };
        let size = header.size_bytes() as usize;
        assert!(
            (size_of::<GcHeader>()..=self.limit - offset).contains(&size),
            "invalid cell extent"
        );
        let aligned = align_up(size, CELL_SIZE);
        self.next += aligned;
        Some(PageCell {
            ptr,
            header,
            offset,
            aligned,
        })
    }
}

/// A cage slot reserved for promotion without reading or writing its header.
/// Dropping it returns the slot exactly as dropping an initialized page does.
pub(crate) struct ReservedPage(CagePage);

impl ReservedPage {
    /// Atomically claim the requested slots before forwarding any objects.
    pub(crate) fn reserve_many(count: usize) -> Option<Vec<Self>> {
        Some(Cage::alloc_pages(count)?.into_iter().map(Self).collect())
    }

    #[cfg(test)]
    pub(crate) fn cage_offset(&self) -> u32 {
        self.0.offset()
    }

    /// Initialize the first touched bytes and turn the slot into a live page.
    pub(crate) fn activate(self, space: SpaceKind) -> Page {
        Page::initialize(self.0, space)
    }
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let h = self.header();
        f.debug_struct("Page")
            .field("cage_offset", &format_args!("0x{:x}", self.run.offset()))
            .field("space", &h.space)
            .field("bump_cursor", &h.bump_cursor)
            .field("allocated_bytes", &h.allocated_bytes)
            .field("age_mark", &h.age_mark)
            .finish()
    }
}

/// Recover the [`Page`] base address as a raw `*mut u8` from a
/// cage offset (without consulting the cage mutex).
#[inline]
pub fn page_base_from_offset(cage_offset: u32) -> *mut u8 {
    let base = cage_base();
    debug_assert!(!base.is_null());
    let page_base = (cage_offset as usize) & !(PAGE_SIZE - 1);
    // Address comparison may precede ownership validation.
    base.wrapping_add(page_base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compressed::{CAGE_TEST_LOCK, Cage};

    fn ensure_cage() {
        let _ = Cage::ensure_default();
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
        let address = page.base_ptr().addr();
        std::thread::spawn(move || {
            let mut page = page;
            assert_eq!(page.base_ptr().addr(), address);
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
    fn page_base_of_is_o1() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let p = Page::new(SpaceKind::Old).expect("page");
        let mid = p.base_ptr().wrapping_add(PAGE_SIZE / 2);
        assert_eq!(Page::page_base_of(mid), p.base_ptr());
    }

    #[test]
    fn card_table_set_and_test() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut p = Page::new(SpaceKind::Old).expect("page");
        let off = PAGE_HEADER_SIZE + 4 * CARD_SIZE;
        assert!(!p.header().is_card_dirty(off));
        p.mark_card(off);
        assert!(p.header().is_card_dirty(off));
        let mut hit = 0;
        p.header().for_each_dirty_card(|_, _| hit += 1);
        assert_eq!(hit, 1);
        p.header_mut().clear_cards();
        assert!(!p.header().is_card_dirty(off));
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
