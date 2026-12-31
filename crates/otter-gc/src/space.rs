//! Heap spaces: young (semispace), old (free-list), large object (old and
//! young).
//!
//! # Contents
//!
//! - [`NewSpace`] — pair of semispaces with bump alloc in
//!   from-space, flipped on scavenge; its capacity starts at
//!   [`DEFAULT_NEW_SPACE_PAGES`]. Backing pages arrive in pairs on demand.
//!   Sustained survival grows its capacity, faster for heavy promotion into old pages.
//!   A full sweep discounts growth credit when promoted objects die quickly.
//! - [`VacantRange`] binds an unused extent to its owning old page.
//! - [`OldSpace`] — list of pages plus a size-classed free list over
//!   swept holes, with external range stacks and a nonempty-class bitmap;
//!   allocation reuses holes first, then bumps, then
//!   grows; pages get marked-and-swept on a full GC.
//! - [`LargeObjectSpace`] — one region per oversized allocation,
//!   spanning as many consecutive pages as the body needs. The young one
//!   holds large bodies the nursery admitted; a scavenge hands survivors'
//!   regions to the old one and releases the rest.
//!
//! # Invariants
//!
//! - `NewSpace::flip()` exchanges the survivor prefix after all forwarding
//!   reads. Mutator allocation continues after the survivors and reuses the
//!   reset source tail. The next evacuation starts with empty `to` pages.
//! - Promotion (young → old) happens inside the scavenger for objects
//!   below their page's `age_mark`, i.e. objects that already survived one
//!   scavenge. New-space pages carry the mark; old-space pages do not.
//! - Typed page arenas bind each index to its storage. Bump probes use
//!   compact slots repaired by the old arena after reaping. Old and large
//!   spaces index only the first page of each owned region.
//!   Standby reservations and released regions cannot satisfy a handle lookup.
//! - Old allocation reuses swept holes, then available page tails. Promotion
//!   preflight guarantees capacity before the first forwarding write; existing
//!   contiguous tail space can satisfy that guarantee without standby pages.
//! - Nursery page vectors grow with demand, independently from the logical limit.
//! - The nursery index contains exactly the active semispace. A flip
//!   rebuilds it only when survivor pages change sides.
//! - The cleanup list retains only copied survivors after a scavenge.
//!   A promoted cell leaves the list and is reclaimed by the old space.
//! - Copy-space allocation and young large bodies share the nursery budget.
//!   A claimed mutator tail stops before bytes already used by large bodies.
//!   Evacuation still has the full to-space capacity.
//! - Standby slots retain the cage's reuse order across scavenges and refills.
//!   Only promotion or old-space allocation initializes a slot. A full
//!   collection's page reap returns unused reservations to the cage.
//! - A memory-releasing full sweep discards unused nursery payload physically,
//!   preserving out-of-line metadata, virtual addresses and semispace capacity.
//! - The same request may discard recovered old ranges and unused bump tails;
//!   only filler headers retain their OS pages.
//!
//! # See also
//!
//! - GC architecture plan §2.3 (NewSpace / OldSpace / LOS rows).

use crate::compressed::RawGc;
use crate::oom::OutOfMemory;
use crate::page::{CELL_SIZE, PAGE_HEADER_SIZE, PAGE_PAYLOAD_SIZE, PAGE_SIZE};
use crate::page::{LARGE_OBJECT_THRESHOLD, Page, ReservedPage, SpaceKind, align_up};
use std::collections::VecDeque;

/// Young-gen pages per semispace at creation, its starting capacity. With
/// 256 KiB pages this gives a 4 MiB nursery.
pub const DEFAULT_NEW_SPACE_PAGES: usize = 16;

/// Most pages a semispace's capacity grows to: 32 MiB. A larger nursery
/// gives short-lived objects more allocation to die in before a scavenge
/// copies them.
pub const MAX_NEW_SPACE_PAGES: usize = 128;

/// Two-semispace young generation.
pub struct NewSpace {
    from: PageArena<Nursery>,
    to: Vec<Page>,
    /// Cage offsets of the from-space bodies whose type has a reclamation
    /// hook. A scavenge visits only these to reclaim the dead ones, never
    /// the dead cells around them.
    cleanup: Vec<u32>,
    /// Page index inside `from` currently being bump-allocated.
    active: usize,
    /// Page index inside `to` the scavenger currently copies survivors into.
    /// Pages before it are full for every request: each object is at most
    /// half a page, so a page is left only once it is more than half full.
    to_active: usize,
    /// Pages each semispace holds before a scavenge is due: the nursery's
    /// capacity, doubled by [`Self::note_survival_at_limit`] once enough survives.
    capacity: usize,
    /// Survival above the growth floor, accumulated only after the nursery
    /// filled. Entirely reclaimed cycles cancel earlier low-survival credit.
    growth_credit: usize,
    /// Most pages the capacity may grow to.
    max_pages: usize,
}

impl NewSpace {
    /// Create a new nursery with `initial_pages` capacity per side and one
    /// initialized page on each side. Remaining pages arrive on demand.
    pub fn new(initial_pages: usize) -> Result<Self, OutOfMemory> {
        // The capacity starts at `initial_pages` and grows, after scavenges
        // whose survivors filled it, up to `MAX_NEW_SPACE_PAGES`.
        let max_pages = MAX_NEW_SPACE_PAGES;
        let initial_pages = initial_pages.clamp(1, max_pages);
        let mut from = PageArena::nursery();
        let mut to = Vec::new();
        from.push(Page::new(SpaceKind::NewFrom).ok_or(OutOfMemory::CageExhausted)?);
        to.push(Page::new(SpaceKind::NewTo).ok_or(OutOfMemory::CageExhausted)?);
        Ok(Self {
            from,
            to,
            cleanup: Vec::new(),
            active: 0,
            to_active: 0,
            capacity: initial_pages,
            growth_credit: 0,
            max_pages,
        })
    }

    /// Whether the capacity is already at its largest page count.
    #[must_use]
    pub fn at_maximum(&self) -> bool {
        self.capacity >= self.max_pages
    }

    /// The nursery's capacity in bytes: one semispace's pages.
    #[must_use]
    pub fn capacity_bytes(&self) -> usize {
        self.capacity * crate::page::PAGE_SIZE
    }

    /// Adapt the nursery after a collection forced by its allocation limit.
    /// Ignore recurring survival up to one eighth of the processed bytes.
    /// A promoted copy also consumes old space, advancing the next major.
    /// As these copies rise from one eighth to one quarter of the traffic,
    /// reduce the discount to zero. Credit never exceeds actual survival.
    /// Large objects change spaces in place and incur no extra copy cost.
    pub(crate) fn note_survival_at_limit(&mut self, stats: &crate::scavenger::ScavengeStats) {
        if self.at_maximum() {
            return;
        }
        let survived = stats.copied_bytes + stats.promoted_bytes + stats.promoted_large_bytes;
        let floor = (survived + stats.reclaimed_bytes) / 8;
        let discount = floor.saturating_sub(stats.promoted_bytes.saturating_sub(floor));
        self.growth_credit = self
            .growth_credit
            .saturating_add(survived)
            .saturating_sub(discount);
        if self.growth_credit > self.capacity_bytes() {
            self.capacity = (self.capacity * 2).min(self.max_pages);
            self.growth_credit = 0;
        }
    }

    /// Weight past evacuation pressure by the fraction of the old generation
    /// still live after a full sweep. Bursts of short-lived promotions should
    /// not keep accumulating credit across otherwise independent batches.
    /// This affects future growth only. No pages or allocation limits move.
    pub(crate) fn note_old_survival(&mut self, before: u64, live: u64) {
        if live < before && self.growth_credit != 0 {
            self.growth_credit =
                (self.growth_credit as u128 * u128::from(live) / u128::from(before)) as usize;
        }
    }

    /// Track a fresh from-space body whose type has a reclamation hook.
    #[inline]
    pub(crate) fn track_cleanup<T>(
        &mut self,
        installed: &crate::page::Installed<'_, T, impl crate::heap::TailSlot>,
    ) {
        self.cleanup.push(installed.offset());
    }

    /// Reuse the cleanup buffer as the survivor list. Remove each tracked
    /// body before running user cleanup so unwinding cannot register a
    /// reclaimed payload for a second call.
    pub(crate) fn relocate_cleanup(
        &mut self,
        mut survivor: impl FnMut(RawGc) -> Option<crate::header::Evacuated>,
    ) {
        let mut entries = std::mem::take(&mut self.cleanup);
        entries.retain_mut(|offset| {
            let Some(target) = survivor(RawGc(*offset)).filter(|target| !target.promoted()) else {
                return false;
            };
            *offset = target.offset();
            true
        });
        self.cleanup = entries;
    }

    /// Whether `offset` is tracked; only debug verification asks.
    #[cfg(debug_assertions)]
    pub(crate) fn tracks_cleanup(&self, offset: u32) -> bool {
        self.cleanup.contains(&offset)
    }

    /// Bump-allocate in the same window an allocation buffer would claim.
    pub fn alloc(&mut self, size_aligned: usize, large_bytes: usize) -> Option<u32> {
        self.take_tail(size_aligned, large_bytes)?;
        self.from.bump_alloc(self.active, size_aligned)
    }

    /// Return the bytes available for large cells after the current from-space
    /// bump extent, including reserved prefixes and the tails it has passed.
    /// The caller publishes any live allocation buffer before asking.
    pub(crate) fn available_for_large(&self) -> usize {
        let page = &self.from[self.active];
        let extent = self.active * PAGE_SIZE + page.header().bump_cursor();
        self.capacity_bytes().saturating_sub(extent)
    }

    /// The mutator retires its buffer before switching nursery pages.
    pub(crate) fn active_page(&self) -> &Page {
        &self.from[self.active]
    }

    /// Hand the available tail of a from-space page to the mutator. The
    /// limit accounts for large bodies already charged to the nursery.
    /// The page cursor stays at the returned start until the owner publishes
    /// its top. A failed search leaves the active page unchanged.
    pub(crate) fn take_tail(
        &mut self,
        min_bytes: usize,
        large_bytes: usize,
    ) -> Option<(usize, usize)> {
        let copy_budget = self.capacity_bytes().saturating_sub(large_bytes);
        let mut active = self.active;
        loop {
            let page_limit = copy_budget
                .saturating_sub(active * PAGE_SIZE)
                .min(PAGE_SIZE);
            let last_start = page_limit.checked_sub(min_bytes)?;
            if last_start < PAGE_HEADER_SIZE {
                return None;
            }
            if active == self.from.len() {
                let from = Page::new(SpaceKind::NewFrom)?;
                let to = Page::new(SpaceKind::NewTo)?;
                self.from.push(from);
                self.to.push(to);
            }
            let page = &self.from[active];
            let cursor = page.header().bump_cursor();
            if cursor <= last_start {
                self.active = active;
                let base = page.base_address();
                return Some((base + cursor, base + page_limit));
            }
            active += 1;
        }
    }

    /// Bump-allocate inside `to`-space — used by the scavenger
    /// while evacuating survivors.
    pub fn alloc_in_to(&mut self, size_aligned: usize) -> Option<u32> {
        // One moving to-space top: never rescan the pages already filled.
        while let Some(page) = self.to.get_mut(self.to_active) {
            if let Some(offset) = page.bump_alloc(size_aligned) {
                return Some(offset);
            }
            self.to_active += 1;
        }
        // To-space ran out — would need to promote remainder to
        // old-gen. The scavenger handles that path; this fn
        // returns None here.
        None
    }

    /// Iterate over the from-space pages.
    pub fn from_pages(&self) -> &[Page] {
        &self.from
    }

    /// Only pages on the allocating side can resolve mutator handles.
    #[inline]
    pub(crate) fn region_page(&self, offset: u32) -> Option<&Page> {
        self.from.get(offset)
    }

    /// Evacuation takes this buffer and returns all pages before the flip.
    pub(crate) fn to_pages_mut(&mut self) -> &mut Vec<Page> {
        &mut self.to
    }

    /// Iterate over the to-space pages.
    pub fn to_pages(&self) -> &[Page] {
        &self.to
    }

    /// Number of from-space pages.
    pub fn from_page_count(&self) -> usize {
        self.from.len()
    }

    /// Bytes allocated in from-space across all pages.
    pub fn allocated_bytes(&self) -> usize {
        self.from.iter().map(|p| p.header().allocated_bytes()).sum()
    }

    /// Mark and exchange the survivor pages, then resume allocation above
    /// their copies. The scavenger has joined all workers, updated roots
    /// and weak observations, and finalized dead objects before this point.
    pub fn flip(&mut self) {
        self.active = self.from.flip(&mut self.to);
        self.to_active = 0;
    }
}

mod owned_pages;
use owned_pages::{Large, Nursery, Old, PageArena, Sparse};
mod discard;
pub(crate) use discard::VacantPayload;
mod free_list;
use free_list::{FreeEntry, OldFreeList};

/// Single-use permission to replace an old range with a filler. Only the
/// space managing free ranges can name the page and bounds. An active
/// buffer is derived directly from the heap so a caller cannot substitute
/// an arbitrary offset or move the cursor before publication.
pub(crate) struct VacantRange<'page> {
    page: &'page Page,
    offset: u32,
    size: usize,
}

impl<'page> VacantRange<'page> {
    pub(crate) fn publish_lab(heap: &'page crate::GcHeap, charge_black: bool) {
        let Some((space, offset, size)) = heap.active_old_lab() else {
            return;
        };
        let page = space.pages.page(offset);
        Page::cap_old_range(Self { page, offset, size });
        // Charge the extent once at refill. Later cursor syncs only cap it.
        if charge_black {
            page.header().account_live_bytes(size);
        }
    }

    #[inline]
    pub(crate) fn into_parts(self) -> (&'page Page, u32, usize) {
        (self.page, self.offset, self.size)
    }
}

/// Old-generation space: a list of pages plus a size-classed free list
/// over swept holes and retired page tails. Allocation takes a fitting free
/// range first, then bumps in one of the few pages that still have room,
/// then grows by one page; it never walks the full page list.
pub struct OldSpace {
    pages: PageArena<Sparse<Old>>,
    free_list: OldFreeList,
    /// Empty pages reserved up front by the scavenger so promotion can
    /// never hit cage exhaustion after the first forwarding write. Held
    /// OUTSIDE `pages` and drawn one at a time only when neither the free
    /// list nor an existing page can serve an allocation — keeping them
    /// out of the bump scan preserves the partially-filled tail page as
    /// the primary bump target across scavenges (appending reserves to
    /// `pages` used to bury it behind fresh empties, leaking one
    /// near-empty page per scavenge). Unused pages stay here for the next
    /// scavenge and return to the cage when a full collection reaps pages.
    standby: VecDeque<ReservedPage>,
    /// Linear allocation area carved from one free-list range: allocations
    /// bump through it, so the free list is consulted once per range rather
    /// than split and re-inserted per object. Its unused part always starts
    /// with a free filler header, keeping the page walkable.
    lab: Option<FreeEntry>,
    /// Sum of every page's `allocated_bytes`: the bytes cells occupy,
    /// maintained by every allocation and return and recounted after a sweep.
    allocated: usize,
}

/// Bump room below which an old page closes: its tail becomes one free-list
/// range and the page stops being probed for bump allocation.
const OPEN_PAGE_MIN_ROOM: usize = 2048;

impl OldSpace {
    /// Empty old-space; pages are added lazily as old-gen alloc
    /// demand arrives.
    pub fn new() -> Self {
        Self {
            pages: PageArena::default(),
            free_list: OldFreeList::default(),
            standby: VecDeque::new(),
            lab: None,
            allocated: 0,
        }
    }

    /// Allocate `size_aligned` bytes in old-space: reuse a swept free
    /// range when one fits, otherwise bump, otherwise grow by one page.
    pub fn alloc(&mut self, size_aligned: usize) -> Result<u32, OutOfMemory> {
        let offset = self.alloc_inner(size_aligned)?;
        self.allocated += size_aligned;
        Ok(offset)
    }

    fn alloc_inner(&mut self, size_aligned: usize) -> Result<u32, OutOfMemory> {
        if size_aligned == 0
            || !size_aligned.is_multiple_of(CELL_SIZE)
            || size_aligned > PAGE_PAYLOAD_SIZE
        {
            return Err(OutOfMemory::AllocationTooLarge {
                requested_bytes: size_aligned as u64,
                max_bytes: PAGE_PAYLOAD_SIZE as u64,
            });
        }
        let range = match self.lab.take() {
            Some(lab) if lab.size as usize >= size_aligned => Some(lab),
            // An exhausted area's rest is already a filler-capped range.
            Some(lab) => {
                self.free_list.push(lab.offset, lab.size as usize);
                self.free_list.take(size_aligned)
            }
            None => self.free_list.take(size_aligned),
        };
        if let Some(entry) = range {
            let (offset, rest) = self.reuse_range(entry, size_aligned);
            self.lab = rest;
            return Ok(offset);
        }
        // Probe only pages that still have bump room, newest first. A page
        // whose room drops below `OPEN_PAGE_MIN_ROOM` hands its tail to the
        // free list and closes, so a full heap never costs a page scan.
        let mut index = self.pages.open_count();
        while index > 0 {
            index -= 1;
            let page = self.pages.open_mut(index);
            if let Some(offset) = page.bump_alloc(size_aligned) {
                return Ok(offset);
            }
            if page.bump_remaining() < OPEN_PAGE_MIN_ROOM {
                Self::retire_bump_tail(&mut self.free_list, page);
                self.pages.close(index);
            }
        }
        let mut page = self.next_page()?;
        let offset = page
            .bump_alloc(size_aligned)
            .ok_or(OutOfMemory::AllocationTooLarge {
                requested_bytes: size_aligned as u64,
                max_bytes: PAGE_PAYLOAD_SIZE as u64,
            })?;
        self.pages.push_old(page, true);
        Ok(offset)
    }

    /// A linear area of at least `min` and at most `max` bytes. Swept holes
    /// come first, as for [`Self::alloc`]: one of at least `want` bytes,
    /// else one that fits `min`; then the newest open page's bump tail; then
    /// a fresh page. A hole, tail or page larger than `max` gives `max` and
    /// keeps the rest for later requests. The bytes count as allocated until
    /// [`Self::return_lab`] gives back the unused rest. Nothing here walks
    /// the page list.
    pub(crate) fn take_lab(
        &mut self,
        min: usize,
        want: usize,
        max: usize,
    ) -> Result<(u32, usize), OutOfMemory> {
        debug_assert!(min <= want && want <= max && max <= PAGE_PAYLOAD_SIZE);
        let (offset, len) = self.take_lab_inner(min, want, max)?;
        self.allocated += len;
        Ok((offset, len))
    }

    fn take_lab_inner(
        &mut self,
        min: usize,
        want: usize,
        max: usize,
    ) -> Result<(u32, usize), OutOfMemory> {
        if let Some(entry) = self
            .free_list
            .take(want)
            .or_else(|| self.free_list.take(min))
        {
            let len = (entry.size as usize).min(max);
            let (offset, rest) = self.reuse_range(entry, len);
            if let Some(rest) = rest {
                self.push_free_range(rest.offset, rest.size as usize);
            }
            return Ok((offset, len));
        }
        while let Some(index) = self.pages.open_count().checked_sub(1) {
            let page = self.pages.open_mut(index);
            let room = page.bump_remaining();
            if room >= min {
                let len = room.min(max);
                let offset = page.bump_alloc(len).expect("aligned LAB fits page");
                if room - len < OPEN_PAGE_MIN_ROOM {
                    Self::retire_bump_tail(&mut self.free_list, page);
                    self.pages.close(index);
                }
                return Ok((offset, len));
            }
            Self::retire_bump_tail(&mut self.free_list, page);
            self.pages.close(index);
        }
        let mut page = self.next_page()?;
        let len = page.bump_remaining().min(max);
        let offset = page
            .bump_alloc(len)
            .ok_or(OutOfMemory::AllocationTooLarge {
                requested_bytes: min as u64,
                max_bytes: PAGE_PAYLOAD_SIZE as u64,
            })?;
        let open = page.bump_remaining() >= OPEN_PAGE_MIN_ROOM;
        self.pages.push_old(page, open);
        Ok((offset, len))
    }

    /// Return the unused `size` bytes at `offset` of an area
    /// [`Self::take_lab`] or [`Self::alloc`] handed out: cap them with a free
    /// filler so the page stays walkable and list them for reuse.
    pub(crate) fn return_lab(&mut self, offset: u32, size: usize) {
        if size == 0 {
            return;
        }
        let page = self.pages.page_mut(offset);
        Page::cap_old_range(VacantRange { page, offset, size });
        page.refund_tail(size);
        self.allocated -= size;
        self.push_free_range(offset, size);
    }

    /// Both individual allocations and LABs consume a prefix of an
    /// unlisted range. The remaining filler stays walkable until reused.
    #[inline]
    fn reuse_range(&mut self, entry: FreeEntry, len: usize) -> (u32, Option<FreeEntry>) {
        let (offset, rest) = entry.consume(len);
        let page = self.pages.page_mut(offset);
        if let Some(suffix) = &rest {
            Page::cap_old_range(VacantRange {
                page,
                offset: suffix.offset,
                size: suffix.size as usize,
            });
        }
        page.charge_reuse(len);
        (offset, rest)
    }

    fn retire_bump_tail(free_list: &mut OldFreeList, page: &mut Page) {
        if let Some((offset, size)) = page.retire_tail() {
            free_list.push(offset, size);
        }
    }

    /// Close every page to allocation for a sweep: no free range and no bump
    /// room remains until [`Self::apply_swept_page`] reopens a page with
    /// what its walk found. Pages taken from here on are fresh. Until then a
    /// page counts the bytes its mark found live.
    pub(crate) fn begin_sweep(&mut self) {
        self.clear_free_list();
        self.pages.begin_sweep();
        self.recount_allocated();
    }

    /// Cap each hole once before listing it or deferring it for discard.
    pub(crate) fn apply_swept_page(
        &mut self,
        base: u32,
        bump_cursor: usize,
        allocated: usize,
        ranges: impl Iterator<Item = (u32, u32)>,
        deferred: Option<&mut Vec<(u32, u32)>>,
    ) {
        let previous = self.pages.finish_sweep(base, |page| {
            let capped = ranges.inspect(|&(offset, size)| {
                Page::cap_old_range(VacantRange {
                    page,
                    offset,
                    size: size as usize,
                });
            });
            if let Some(holes) = deferred {
                holes.extend(capped);
            } else {
                for (offset, size) in capped {
                    self.free_list.push(offset, size as usize);
                }
            }
            page.finish_sweep(bump_cursor, allocated)
        });
        self.allocated = self.allocated - previous + allocated;
    }

    /// Whether an allocation can reuse space without taking a fresh page:
    /// a listed range, the linear area or a page with bump room.
    pub(crate) fn has_reusable_space(&self) -> bool {
        self.lab.is_some() || !self.free_list.is_empty() || self.pages.open_count() != 0
    }

    /// Account the walked page at `base` as holding nothing. It stays closed
    /// to allocation until [`Self::reap_swept_pages`] returns it.
    pub(crate) fn apply_dead_page(&mut self, base: u32) {
        self.allocated -= self.pages.page_mut(base).finish_sweep(PAGE_HEADER_SIZE, 0);
    }

    /// Return the pages a sweep found without survivors, and every unused
    /// standby page, to the cage. No free range lies in them: their walks
    /// listed none and the sweep closed every page first.
    pub(crate) fn reap_swept_pages(&mut self, dead: &[u32]) -> usize {
        let before = self.pages.len();
        self.pages.reap(dead);
        self.standby.clear();
        self.recount_allocated();
        before - self.pages.len()
    }

    /// Drop every free-list entry; the sweep that follows rebuilds the
    /// list from the pages that survive it.
    pub(crate) fn clear_free_list(&mut self) {
        // The linear area is a filler-capped free range the sweep finds and
        // lists again, so it must not stay reserved beside that entry.
        self.lab = None;
        self.free_list.clear();
    }

    /// Record one swept free range (already capped by a `FREE_TAG`
    /// filler header) for reuse.
    pub(crate) fn push_free_range(&mut self, offset: u32, size: usize) {
        self.free_list.push(offset, size);
    }

    /// The cage supplies retained pages first. Consume claims in that
    /// order so refills cannot bury them under fresh reservations.
    fn next_page(&mut self) -> Result<Page, OutOfMemory> {
        match self.standby.pop_front() {
            Some(reserved) => Ok(reserved.activate(SpaceKind::Old)),
            None => Page::new(SpaceKind::Old).ok_or(OutOfMemory::CageExhausted),
        }
    }

    /// Atomically reserve empty standby pages before a copying collection.
    ///
    /// The cage acquires all missing slots in one transaction, leaving the
    /// old space unchanged if the complete reservation cannot fit. A slot
    /// gets a header only when an allocation needs to take it into use.
    ///
    /// `max_promotion_bytes` bounds all bytes that may be promoted, including
    /// descendants. When the newest page can hold that entire bound, its tail
    /// already proves capacity. Pages still held from an earlier reservation
    /// count toward `count`; only the shortfall comes from the cage.
    pub(crate) fn reserve_promotion_pages(
        &mut self,
        count: usize,
        max_promotion_bytes: usize,
    ) -> Result<(), OutOfMemory> {
        if self
            .pages
            .last()
            .is_some_and(|page| page.bump_remaining() >= max_promotion_bytes)
        {
            return Ok(());
        }
        let missing = count.saturating_sub(self.standby.len());
        if missing == 0 {
            return Ok(());
        }
        let reserved = ReservedPage::reserve_many(missing).ok_or(OutOfMemory::CageExhausted)?;
        if self.standby.capacity() == 0 {
            self.standby = reserved.into();
        } else {
            self.standby.extend(reserved);
        }
        Ok(())
    }

    /// Empty pages currently held for promotion.
    #[must_use]
    pub fn standby_page_count(&self) -> usize {
        self.standby.len()
    }

    /// Take ownership of a page whose objects are already live.
    ///
    /// Used by the image restore path, which fills a page from a captured
    /// byte image and relocates its pointers before handing it over. The
    /// free list is untouched: the page arrives fully bump-allocated.
    pub(crate) fn adopt_page(&mut self, page: Page) {
        self.allocated += page.header().allocated_bytes();
        self.pages.push_old(page, false);
    }

    /// Total old-space pages.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Iterate over old-space pages.
    pub fn pages(&self) -> &[Page] {
        &self.pages
    }

    pub(crate) fn region_page(&self, offset: u32) -> Option<&Page> {
        self.pages.get(offset)
    }

    pub(crate) fn owns_region_start(&self, offset: u32) -> bool {
        self.pages.owns_region_start(offset)
    }

    /// Bytes allocated in old-space: the sum of every page's allocated bytes.
    pub fn allocated_bytes(&self) -> usize {
        debug_assert_eq!(
            self.allocated,
            self.pages
                .iter()
                .map(|p| p.header().allocated_bytes())
                .sum::<usize>()
        );
        self.allocated
    }

    /// Recount [`Self::allocated_bytes`] from the pages a reap kept, whose
    /// allocated bytes a sweep set to what survived.
    fn recount_allocated(&mut self) {
        self.allocated = self
            .pages
            .iter()
            .map(|page| page.header().allocated_bytes())
            .sum();
    }

    /// Clear the live-bytes counter on every page so a fresh
    /// mark phase can accumulate.
    pub fn reset_live_bytes(&mut self) {
        self.pages.reset_live_bytes();
    }
}

impl Default for OldSpace {
    fn default() -> Self {
        Self::new()
    }
}

/// Large-object space: one page per oversized allocation.
/// Allocations whose total size exceeds [`LARGE_OBJECT_THRESHOLD`]
/// land in the old one, or in the young one ([`SpaceKind::NewLarge`])
/// while the nursery admits them.
pub struct LargeObjectSpace {
    kind: SpaceKind,
    pages: PageArena<Sparse<Large>>,
    allocated_bytes: usize,
}

impl LargeObjectSpace {
    /// Empty old LOS.
    pub fn new() -> Self {
        Self::of_kind(SpaceKind::Large)
    }

    /// Empty young LOS.
    pub fn new_young() -> Self {
        Self::of_kind(SpaceKind::NewLarge)
    }

    fn of_kind(kind: SpaceKind) -> Self {
        debug_assert!(matches!(kind, SpaceKind::Large | SpaceKind::NewLarge));
        Self {
            kind,
            pages: PageArena::default(),
            allocated_bytes: 0,
        }
    }

    /// Hand every page to `old` (whose kind it takes) when `promoted` holds
    /// for its object, and release the others; returns the released pages'
    /// allocated bytes. The young space ends empty.
    pub fn promote_or_release(
        &mut self,
        old: &mut Self,
        mut promoted: impl FnMut(&Page) -> bool,
    ) -> usize {
        debug_assert_eq!(self.kind, SpaceKind::NewLarge);
        debug_assert_eq!(old.kind, SpaceKind::Large);
        let mut released = 0;
        self.allocated_bytes = 0;
        for mut page in self.pages.drain() {
            let bytes = page.header().allocated_bytes();
            if promoted(&page) {
                page.set_space(SpaceKind::Large);
                old.adopt_page(page);
            } else {
                released += bytes;
            }
        }
        released
    }

    /// Allocate one page for `size_aligned` bytes (caller has
    /// already aligned). Returns the cage offset of the payload
    /// (header position). The page is dedicated to this single
    /// allocation.
    pub fn alloc(&mut self, size_aligned: usize) -> Result<u32, OutOfMemory> {
        debug_assert!(size_aligned > LARGE_OBJECT_THRESHOLD);
        // The region is sized to the body, not the other way round: a
        // string or backing store larger than one page spans as many as it
        // needs, as one variable-sized chunk. A fixed one-page region would
        // make any body over ~128 KiB unallocatable, which for string
        // storage means unrepresentable.
        let span = size_aligned
            .saturating_add(PAGE_HEADER_SIZE)
            .div_ceil(PAGE_SIZE);
        let span = u32::try_from(span.max(1)).map_err(|_| OutOfMemory::AllocationTooLarge {
            requested_bytes: size_aligned as u64,
            max_bytes: u64::from(u32::MAX) * PAGE_SIZE as u64,
        })?;
        let mut page = Page::new_spanning(self.kind, span).ok_or(OutOfMemory::CageExhausted)?;
        let offset = page
            .bump_alloc(size_aligned)
            .ok_or(OutOfMemory::CageExhausted)?;
        self.pages.push(page);
        self.allocated_bytes += size_aligned;
        Ok(offset)
    }

    /// Adopt a complete promoted or restored region without copying its body.
    pub(crate) fn adopt_page(&mut self, page: Page) {
        debug_assert_eq!(page.header().space(), self.kind);
        self.allocated_bytes += page.header().allocated_bytes();
        self.pages.push(page);
    }

    /// Total LOS pages.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Iterate LOS pages.
    pub fn pages(&self) -> &[Page] {
        &self.pages
    }

    pub(crate) fn region_page(&self, offset: u32) -> Option<&Page> {
        self.pages.get(offset)
    }

    pub(crate) fn owns_region_start(&self, offset: u32) -> bool {
        self.pages.owns_region_start(offset)
    }

    /// Bytes in large cells owned by this space.
    pub fn allocated_bytes(&self) -> usize {
        self.allocated_bytes
    }

    /// Drop LOS pages whose object is unreachable after the
    /// mark phase.
    pub fn reap_dead_pages(&mut self) -> usize {
        let before = self.pages.len();
        let allocated = &mut self.allocated_bytes;
        self.pages.retain(|page| {
            let header = page.header();
            if header.live_bytes() == 0 {
                *allocated -= header.allocated_bytes();
                return false;
            }
            true
        });
        before - self.pages.len()
    }

    /// Reset live-bytes for next mark cycle.
    pub fn reset_live_bytes(&mut self) {
        self.pages.reset_live_bytes();
    }
}

impl Default for LargeObjectSpace {
    fn default() -> Self {
        Self::new()
    }
}

/// Round an allocation size (header + payload) up to the cell
/// boundary, with a minimum of one cell so every allocation
/// has at least the forwarding-pointer's worth of payload.
#[inline]
pub fn align_alloc_size(total_bytes: usize) -> usize {
    align_up(total_bytes, CELL_SIZE).max(CELL_SIZE)
}

/// Slot type alias used throughout the GC for clarity — every
/// trace function and barrier sees `*mut RawGc`.
pub type Slot = *mut RawGc;

// Use PAGE_HEADER_SIZE so the import is not flagged as unused.
const _: usize = PAGE_HEADER_SIZE;

#[cfg(test)]
mod tests {

    /// Reap, as a sweep would, every old page no mark reached.
    fn reap_unmarked(old: &mut OldSpace) -> usize {
        old.begin_sweep();
        let dead: Vec<u32> = old
            .pages()
            .iter()
            .filter(|page| page.header().live_bytes() == 0)
            .map(Page::cage_offset)
            .collect();
        old.reap_swept_pages(&dead)
    }
    use super::*;
    use crate::compressed::{CAGE_TEST_LOCK, Cage};

    fn ensure_cage() {
        let _ = Cage::ensure_default();
    }

    #[test]
    fn nursery_index_follows_growth_and_partial_full_and_empty_flips() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut nursery = NewSpace::new(MAX_NEW_SPACE_PAGES).unwrap();
        assert!(nursery.to.capacity() < MAX_NEW_SPACE_PAGES);
        assert_eq!(nursery.capacity_bytes(), MAX_NEW_SPACE_PAGES * PAGE_SIZE);
        for _ in 0..MAX_NEW_SPACE_PAGES {
            nursery.alloc(PAGE_PAYLOAD_SIZE, 0).unwrap();
        }
        for copies in [3, MAX_NEW_SPACE_PAGES, 0] {
            let previous = nursery
                .from_pages()
                .iter()
                .map(Page::cage_offset)
                .collect::<Vec<_>>();
            for _ in 0..copies {
                nursery.alloc_in_to(PAGE_PAYLOAD_SIZE).unwrap();
            }
            nursery.flip();
            assert_eq!(nursery.allocated_bytes(), copies * PAGE_PAYLOAD_SIZE);
            for (slot, &base) in previous.iter().enumerate() {
                assert_eq!(nursery.region_page(base).is_some(), slot >= copies);
            }
            for page in nursery.from_pages() {
                let offset = page.cage_offset() + PAGE_HEADER_SIZE as u32;
                assert!(std::ptr::eq(nursery.region_page(offset).unwrap(), page));
                assert_eq!(page.header().space(), SpaceKind::NewFrom);
                assert_eq!(page.header().age_mark(), page.header().bump_cursor());
            }
            for page in nursery.to_pages() {
                assert!(nursery.region_page(page.cage_offset()).is_none());
                assert_eq!(page.header().space(), SpaceKind::NewTo);
                assert_eq!(page.header().bump_cursor(), PAGE_HEADER_SIZE);
                assert_eq!(page.header().age_mark(), PAGE_HEADER_SIZE);
            }
        }
    }

    #[test]
    fn old_alloc_reuses_swept_free_ranges() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut old = OldSpace::new();
        // Bump twice to establish a page, then hand the first range back
        // through the free list (as the sweeper would after covering it
        // with a filler header).
        let first = old.alloc(128).expect("first alloc");
        let _second = old.alloc(128).expect("second alloc");
        let pages_before = old.page_count();
        old.return_lab(first, 128);
        // A fitting allocation reuses the range instead of bumping.
        let reused = old.alloc(64).expect("reused alloc");
        assert_eq!(reused, first, "free-list range must be reused");
        assert_eq!(old.page_count(), pages_before);
        // The split tail stays in the linear area and serves the next fit.
        let tail = old.alloc(64).expect("tail alloc");
        assert_eq!(tail, first + 64, "split tail must be reused next");
    }

    #[test]
    fn a_page_with_little_room_closes_and_its_tail_serves_the_free_list() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut old = OldSpace::new();
        // Fill the first page until less than OPEN_PAGE_MIN_ROOM remains.
        let chunk = 1024;
        let first = old.alloc(chunk).expect("first alloc");
        let fill = PAGE_PAYLOAD_SIZE / chunk - 1;
        for _ in 1..fill {
            old.alloc(chunk).expect("fill alloc");
        }
        assert_eq!(old.page_count(), 1);
        assert_eq!(old.pages.open_count(), 1);
        // A request larger than the remaining room opens a second page and
        // closes the first; its tail joins the free list.
        let big = old.alloc(OPEN_PAGE_MIN_ROOM * 2).expect("big alloc");
        assert_eq!(old.page_count(), 2);
        assert_eq!(old.pages.open_count(), 1, "only the new page stays open");
        assert_ne!(big as usize / PAGE_SIZE, first as usize / PAGE_SIZE);
        // A small request reuses the closed page's tail before bumping.
        let small = old.alloc(64).expect("small alloc");
        assert_eq!(
            small as usize / PAGE_SIZE,
            first as usize / PAGE_SIZE,
            "the retired tail must be reused"
        );
    }

    #[test]
    fn standby_pages_do_not_bury_the_bump_tail() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut old = OldSpace::new();
        let first = old.alloc(64).expect("first alloc");
        let pages_after_first = old.page_count();
        // Reserving standby pages must not enter the bump rotation…
        old.reserve_promotion_pages(4, PAGE_PAYLOAD_SIZE * 2)
            .expect("reserve");
        assert_eq!(old.page_count(), pages_after_first);
        // …so the next allocation keeps filling the same tail page.
        let second = old.alloc(64).expect("second alloc");
        assert_eq!(second, first + 64, "tail page keeps filling");
        reap_unmarked(&mut old);
        assert!(old.standby.is_empty());
    }

    #[test]
    fn allocation_after_reap_cannot_follow_released_free_ranges() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut old = OldSpace::new();
        old.alloc(PAGE_PAYLOAD_SIZE - 1024)
            .expect("nearly full page");
        // The failed fit retires a free tail in the first page.
        old.alloc(2048).expect("second page");
        assert_eq!(reap_unmarked(&mut old), 2);
        old.alloc(64).expect("fresh storage after reap");
        assert_eq!(old.page_count(), 1, "allocation must own a live page");
        assert_eq!(old.allocated_bytes(), 64);
    }

    #[test]
    fn nursery_reserves_only_the_pairs_it_uses() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut nursery = NewSpace::new(4).expect("nursery");
        assert_eq!(nursery.capacity_bytes(), 4 * PAGE_SIZE);
        assert_eq!(
            (nursery.from_pages().len(), nursery.to_pages().len()),
            (1, 1)
        );
        nursery.alloc(PAGE_PAYLOAD_SIZE, 0).expect("first page");
        nursery.alloc(CELL_SIZE, 0).expect("new pair");
        assert_eq!(
            (nursery.from_pages().len(), nursery.to_pages().len()),
            (2, 2)
        );
    }

    #[test]
    fn nursery_limit_follows_the_last_survivor_page_and_large_bytes() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut nursery = NewSpace::new(3).expect("nursery");
        nursery.alloc(PAGE_PAYLOAD_SIZE, 0).expect("first page");
        nursery.alloc(CELL_SIZE, 0).expect("second page");
        // Stand in for an evacuation worker that wrote a survivor to its
        // own page without using the serial copy cursor.
        nursery.to[0].bump_alloc(CELL_SIZE).unwrap();
        nursery.to[1].bump_alloc(2 * CELL_SIZE).unwrap();
        nursery.flip();
        let available = 2 * PAGE_SIZE - PAGE_HEADER_SIZE - 2 * CELL_SIZE;
        assert_eq!(nursery.available_for_large(), available);
        let large = available - 3 * CELL_SIZE;
        let (start, end) = nursery.take_tail(CELL_SIZE, large).unwrap();
        assert_eq!(
            start,
            nursery.from[1].base_address() + PAGE_HEADER_SIZE + 2 * CELL_SIZE
        );
        assert_eq!(end - start, 3 * CELL_SIZE);
        assert!(nursery.alloc(4 * CELL_SIZE, large).is_none());
        assert!(nursery.alloc(3 * CELL_SIZE, large).is_some());
        assert!(nursery.take_tail(CELL_SIZE, large).is_none());
    }

    #[test]
    fn large_byte_totals_follow_promotion_and_sweeping() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut young = LargeObjectSpace::new_young();
        let mut old = LargeObjectSpace::new();
        let bytes = LARGE_OBJECT_THRESHOLD + CELL_SIZE;
        let survivor = young.alloc(bytes).unwrap();
        young.alloc(2 * bytes).unwrap();
        assert_eq!(young.allocated_bytes(), 3 * bytes);
        let released = young.promote_or_release(&mut old, |page| {
            page.cage_offset() == survivor - PAGE_HEADER_SIZE as u32
        });
        assert_eq!(released, 2 * bytes);
        assert_eq!(young.allocated_bytes(), 0);
        assert_eq!(old.allocated_bytes(), bytes);
        assert_eq!(old.reap_dead_pages(), 1);
        assert_eq!(old.allocated_bytes(), 0);
    }

    #[test]
    fn short_lived_promotions_do_not_accumulate_across_full_sweeps() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut nursery = NewSpace::new(4).unwrap();
        let cap = nursery.capacity_bytes();
        for _ in 0..16 {
            for _ in 0..2 {
                nursery.note_survival_at_limit(&crate::scavenger::ScavengeStats {
                    copied_bytes: cap / 2,
                    reclaimed_bytes: cap / 2,
                    ..Default::default()
                });
            }
            nursery.note_old_survival(16, 3);
        }
        assert_eq!(nursery.capacity_bytes(), cap);
        for _ in 0..3 {
            nursery.note_survival_at_limit(&crate::scavenger::ScavengeStats {
                copied_bytes: cap / 2,
                reclaimed_bytes: cap / 2,
                ..Default::default()
            });
            nursery.note_old_survival(0, 0);
            nursery.note_old_survival(16, 16);
        }
        assert_eq!(nursery.capacity_bytes(), cap * 2);
    }

    #[test]
    fn nursery_growth_accounts_for_sustained_old_page_copies() {
        use crate::scavenger::ScavengeStats;
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut nursery = NewSpace::new(4).unwrap();
        let cap = nursery.capacity_bytes();
        let small = ScavengeStats {
            promoted_bytes: cap / 8,
            reclaimed_bytes: 7 * cap / 8,
            ..Default::default()
        };
        for _ in 0..32 {
            nursery.note_survival_at_limit(&small);
        }
        assert_eq!(nursery.growth_credit, 0);
        let burst = ScavengeStats {
            promoted_bytes: 5 * cap / 16,
            reclaimed_bytes: 11 * cap / 16,
            ..Default::default()
        };
        let mut in_place = NewSpace::new(4).unwrap();
        let large = ScavengeStats {
            promoted_bytes: 0,
            promoted_large_bytes: burst.promoted_bytes,
            ..burst
        };
        for _ in 0..4 {
            nursery.note_survival_at_limit(&burst);
            in_place.note_survival_at_limit(&large);
        }
        assert_eq!(nursery.capacity_bytes(), cap * 2);
        assert_eq!(in_place.capacity_bytes(), cap);
        // The same working set at double the capacity cannot keep driving
        // growth when most promotions die before the next major sweep.
        let steady = ScavengeStats {
            reclaimed_bytes: 2 * cap - burst.promoted_bytes,
            ..burst
        };
        for _ in 0..8 {
            for _ in 0..6 {
                nursery.note_survival_at_limit(&steady);
            }
            nursery.note_old_survival(3, 1);
        }
        assert_eq!(nursery.capacity_bytes(), 2 * cap);
    }

    #[test]
    fn nursery_expands_for_sustained_survival() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut nursery = NewSpace::new(4).expect("nursery");
        let capacity = nursery.capacity_bytes();
        for _ in 0..64 {
            nursery.note_survival_at_limit(&crate::scavenger::ScavengeStats {
                copied_bytes: capacity / 16,
                reclaimed_bytes: 15 * capacity / 16,
                ..Default::default()
            });
        }
        assert_eq!(nursery.capacity_bytes(), capacity);
        for _ in 0..3 {
            nursery.note_survival_at_limit(&crate::scavenger::ScavengeStats {
                copied_bytes: capacity / 2,
                reclaimed_bytes: capacity / 2,
                ..Default::default()
            });
        }
        assert_eq!(nursery.capacity_bytes(), 2 * capacity);
    }

    #[test]
    fn standby_pages_survive_scavenges_until_a_full_reap() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut old = OldSpace::new();
        old.alloc(64).expect("tail page");
        old.reserve_promotion_pages(3, PAGE_PAYLOAD_SIZE * 3)
            .expect("reserve");
        assert_eq!(old.standby.len(), 3);
        // Other tests' heaps share the cage, so the held pages are compared
        // by identity rather than through the cage's free count.
        let held = |old: &OldSpace| -> Vec<u32> {
            old.standby.iter().map(ReservedPage::cage_offset).collect()
        };
        let before = held(&old);
        // The next scavenge's reservation is covered by the held pages and
        // takes nothing from the cage; a larger one takes only the shortfall.
        old.reserve_promotion_pages(3, PAGE_PAYLOAD_SIZE * 3)
            .expect("reuse");
        assert_eq!(held(&old), before);
        old.reserve_promotion_pages(4, PAGE_PAYLOAD_SIZE * 4)
            .expect("shortfall");
        let after = held(&old);
        assert_eq!(after.len(), 4);
        assert!(before.iter().all(|page| after.contains(page)));
        let pages = old.page_count();
        let reaped = reap_unmarked(&mut old);
        assert!(old.standby.is_empty());
        assert_eq!(reaped, pages);
    }

    #[test]
    fn promotion_refill_preserves_the_cages_reuse_order() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut old = OldSpace::new();
        old.reserve_promotion_pages(2, 2 * PAGE_PAYLOAD_SIZE)
            .unwrap();
        let first = old.standby[0].cage_offset();
        let second = old.standby[1].cage_offset();
        let start = old.alloc(PAGE_PAYLOAD_SIZE).unwrap();
        assert_eq!(start, first + PAGE_HEADER_SIZE as u32);

        old.reserve_promotion_pages(4, 4 * PAGE_PAYLOAD_SIZE)
            .unwrap();
        let (lab, bytes) = old
            .take_lab(PAGE_PAYLOAD_SIZE, PAGE_PAYLOAD_SIZE, PAGE_PAYLOAD_SIZE)
            .unwrap();
        assert_eq!(lab, second + PAGE_HEADER_SIZE as u32);
        assert_eq!(bytes, PAGE_PAYLOAD_SIZE);
        assert_eq!(old.standby_page_count(), 3);
    }

    #[test]
    fn promotion_preflight_uses_existing_tail_without_cage_pages() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let mut old = OldSpace::new();
        let first = old.alloc(64).expect("first alloc");
        let tail = old.pages().last().expect("old page").bump_remaining();
        old.reserve_promotion_pages(2, tail)
            .expect("tail covers nursery");
        assert!(old.standby.is_empty());
        assert_eq!(old.alloc(tail).expect("promote full bound"), first + 64);
        assert_eq!(old.page_count(), 1);

        old.reserve_promotion_pages(2, CELL_SIZE)
            .expect("exhausted tail reserves");
        assert_eq!(old.standby.len(), 2);
        reap_unmarked(&mut old);
        assert!(old.standby.is_empty());
    }

    /// A body larger than one page gets a region spanning as many as it
    /// needs. Refusing it would make any string over ~128 KiB
    /// unrepresentable now that a string's characters live in its own
    /// cell rather than in a side buffer.
    #[test]
    fn a_body_larger_than_a_page_spans_several() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let _ = Cage::ensure_default();
        let mut space = LargeObjectSpace::new();
        let requested = PAGE_PAYLOAD_SIZE + CELL_SIZE;
        let offset = space.alloc(requested).expect("spanning region");
        let page = &space.pages()[0];
        assert!(page.span_pages() >= 2, "region must cover several pages");
        assert_eq!(
            offset,
            page.cage_offset() + PAGE_HEADER_SIZE as u32,
            "the body starts right after the first page's header",
        );
        assert!(
            page.header().bump_cursor() <= page.span_bytes(),
            "the bump cursor stays inside the region",
        );
    }

    /// The region walk sees exactly the one body it holds.
    #[test]
    fn a_spanning_region_walks_to_one_body() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let mut heap = crate::GcHeap::new().unwrap();
        let extra = PAGE_PAYLOAD_SIZE * 2;
        let object = heap
            .alloc_old_trailing_no_collect(
                crate::test_support::OpaqueLeaf { payload: 7 },
                extra,
                |_, _| {},
            )
            .expect("spanning region");
        let published = heap
            .image_pages()
            .find(|p| p.page().span_pages() > 1)
            .unwrap();
        let base = published.page().cage_offset();
        let mut cells = published.cells();
        let cell = cells.next().expect("single large body");
        assert_eq!(base + cell.offset() as u32, object.offset());
        assert_eq!(
            cell.header().payload_size() as usize,
            extra + size_of::<crate::test_support::OpaqueLeaf>()
        );
        assert!(cells.next().is_none());
    }
}
