//! Typed arenas for page ownership and cage lookups.
//!
//! # Contents
//! - [PageArena] owns pages and the index that can resolve them.
//! - [Nursery] indexes the active semispace, rebuilding when copies move in.
//! - [Sparse] is the exact directory of owned region heads. [Old] also tracks open bump pages.
//!
//! # Invariants
//! - A dense slot is local to its arena. Only checked page ownership permits
//!   looking up a cage offset, never a continuation page or a standby slot.
//! - Open pages keep their dense slot and cage page number in four bytes.
//!   Compaction repairs both the sparse index and open slots before use.
//! - Only a joined sweep may tombstone dead old pages before compaction.
//!   Compaction frees index blocks which no longer own a region head.
//! - A caller can borrow pages but cannot reorder the indexed storage.
//! - After evacuation and cleanup, only pages holding copies have to change
//!   sides. Reset source pages stay available to the mutator at zero age.
//!
//! # See also
//! - [super::NewSpace] and [super::OldSpace] own allocation policy.

#![forbid(unsafe_code)]

use super::MAX_NEW_SPACE_PAGES;
use crate::page::{PAGE_HEADER_SIZE, PAGE_SIZE, Page, SpaceKind};

#[derive(Default)]
pub(super) struct PageArena<I> {
    pages: Vec<Page>,
    index: I,
}

impl<I> std::ops::Deref for PageArena<I> {
    type Target = [Page];

    fn deref(&self) -> &Self::Target {
        &self.pages
    }
}

// A 4 GiB cage of 256 KiB pages needs just 14 bits for the page number.
const _: () = assert!(u32::MAX as usize / PAGE_SIZE < u16::MAX as usize);

#[derive(Clone, Copy, PartialEq, Eq)]
struct PageNumber(u16);

impl PageNumber {
    #[inline]
    fn of(offset: u32) -> Self {
        Self((offset as usize / PAGE_SIZE) as u16)
    }

    #[inline]
    fn base(self) -> u32 {
        u32::from(self.0) * PAGE_SIZE as u32
    }
}

// One byte per bucket, at most half full. No deletion between flips.
const BUCKETS: usize = MAX_NEW_SPACE_PAGES * 2;
const _: () = assert!(MAX_NEW_SPACE_PAGES < u8::MAX as usize);

pub(super) struct Nursery([u8; BUCKETS]);

impl Nursery {
    fn insert(&mut self, page: &Page, slot: usize) {
        assert!(slot < MAX_NEW_SPACE_PAGES);
        let mut bucket = PageNumber::of(page.cage_offset()).0 as usize % BUCKETS;
        while self.0[bucket] != u8::MAX {
            bucket = (bucket + 1) % BUCKETS;
        }
        self.0[bucket] = slot as u8;
    }
}

impl PageArena<Nursery> {
    pub(super) fn nursery() -> Self {
        Self {
            pages: Vec::new(),
            index: Nursery([u8::MAX; BUCKETS]),
        }
    }

    pub(super) fn push(&mut self, page: Page) {
        debug_assert_eq!(page.header().space(), SpaceKind::NewFrom);
        self.index.insert(&page, self.pages.len());
        self.pages.push(page);
    }

    #[inline]
    pub(super) fn get(&self, offset: u32) -> Option<&Page> {
        let number = PageNumber::of(offset);
        let mut bucket = number.0 as usize % BUCKETS;
        loop {
            let page = self.pages.get(self.index.0[bucket] as usize)?;
            if page.cage_offset() == number.base() {
                return Some(page);
            }
            bucket = (bucket + 1) % BUCKETS;
        }
    }

    #[inline]
    pub(super) fn bump_alloc(&mut self, active: usize, size: usize) -> Option<u32> {
        self.pages[active].bump_alloc(size)
    }

    /// Workers return a prefix of copy pages. Swap just this prefix so
    /// further allocation reuses the resident source tail instead of
    /// faulting in an equally large, empty second semispace.
    pub(super) fn flip(&mut self, inactive: &mut [Page]) -> usize {
        assert_eq!(self.pages.len(), inactive.len());
        // The join, weak resolution and indexed cleanup have consumed all
        // forwarding headers. Invalidate each old extent before any reuse.
        for page in &mut self.pages {
            page.reset_bump();
        }
        let Some(last) = inactive
            .iter()
            .rposition(|page| page.header().bump_cursor() > PAGE_HEADER_SIZE)
        else {
            // No copies. The active index and all page roles are unchanged.
            return 0;
        };
        let copies = &mut inactive[..=last];
        let sources = &mut self.pages[..=last];
        for page in copies.iter_mut() {
            page.mark_survivors();
            page.set_space(SpaceKind::NewFrom);
        }
        for page in sources.iter_mut() {
            page.set_space(SpaceKind::NewTo);
        }
        sources.swap_with_slice(copies);
        // Workers pop from the end. Give them the displaced, already
        // resident pages first, even for a single survivor each cycle.
        inactive.rotate_left(last + 1);
        self.index.0.fill(u8::MAX);
        for (slot, page) in self.pages.iter().enumerate() {
            self.index.insert(page, slot);
        }
        last
    }
}

// Allocate one 256-byte block per occupied 32 MiB of the cage.
const BLOCK: usize = 128;

#[derive(Clone, Copy)]
struct Slot(u16);

impl Slot {
    const EMPTY: Self = Self(u16::MAX);
}

#[derive(Default)]
pub(super) struct Sparse<K> {
    blocks: Vec<Option<Box<[Slot; BLOCK]>>>,
    kind: K,
}

#[derive(Default)]
pub(super) struct Large;

#[derive(Default)]
pub(super) struct Old {
    open: Vec<OpenPage>,
}

struct OpenPage {
    number: PageNumber,
    slot: Slot,
}

static_assertions::assert_eq_size!(OpenPage, u32);
static_assertions::assert_eq_size!(Slot, u16);

impl PageNumber {
    #[inline]
    fn position(self) -> (usize, usize) {
        let n = self.0 as usize;
        (n / BLOCK, n % BLOCK)
    }
}

impl<K> PageArena<Sparse<K>> {
    #[inline]
    fn indexed_slot(&self, number: PageNumber) -> Option<Slot> {
        let (block, entry) = number.position();
        let slot = self.index.blocks.get(block)?.as_ref()?[entry];
        ((slot.0 as usize) < self.pages.len()).then_some(slot)
    }

    #[inline]
    fn find(&self, number: PageNumber) -> Option<Slot> {
        let slot = self.indexed_slot(number)?;
        let page = &self.pages[slot.0 as usize];
        (page.cage_offset() == number.base()).then_some(slot)
    }

    /// Entries are indexed by the full page number, without collisions.
    /// Insertion publishes after ownership transfers. Compaction clears
    /// each removed head before drop, and drain clears the entire index.
    #[inline]
    pub(super) fn owns_region_start(&self, offset: u32) -> bool {
        let number = PageNumber::of(offset);
        let present = self.indexed_slot(number).is_some();
        debug_assert_eq!(present, self.find(number).is_some());
        present
    }

    #[inline]
    pub(super) fn get(&self, offset: u32) -> Option<&Page> {
        self.find(PageNumber::of(offset))
            .map(|slot| &self.pages[slot.0 as usize])
    }

    fn insert(&mut self, page: Page) -> Slot {
        let (block, entry) = PageNumber::of(page.cage_offset()).position();
        let blocks = &mut self.index.blocks;
        if blocks.len() <= block {
            blocks.resize_with(block + 1, || None);
        }
        let entries = blocks[block].get_or_insert_with(|| Box::new([Slot::EMPTY; BLOCK]));
        let slot = Slot(self.pages.len() as u16);
        assert_eq!(entries[entry].0, Slot::EMPTY.0, "duplicate region head");
        self.pages.push(page);
        entries[entry] = slot;
        slot
    }

    fn compact(&mut self, mut keep: impl FnMut(&Page, Slot) -> bool) {
        let before = self.pages.len();
        // A full cage has 128 blocks. Track occupancy while the survivor
        // scan is already touching each slot, without scanning cold entries.
        const {
            assert!((u32::MAX as usize / PAGE_SIZE) / BLOCK < u128::BITS as usize);
        }
        let mut occupied = 0_u128;
        let mut next = 0;
        self.pages.retain(|page| {
            let (block, slot) = PageNumber::of(page.cage_offset()).position();
            let entry = &mut self.index.blocks[block].as_mut().expect("owned page")[slot];
            if !keep(page, *entry) {
                *entry = Slot::EMPTY;
                return false;
            }
            occupied |= 1_u128 << block;
            *entry = Slot(next);
            next += 1;
            true
        });
        if self.pages.len() < before {
            let used = (u128::BITS - occupied.leading_zeros()) as usize;
            self.index.blocks.truncate(used);
            for (i, block) in self.index.blocks.iter_mut().enumerate() {
                if occupied & (1_u128 << i) == 0 {
                    *block = None;
                }
            }
        }
    }

    pub(super) fn reset_live_bytes(&mut self) {
        for page in &mut self.pages {
            page.reset_live_bytes();
        }
    }
}

impl PageArena<Sparse<Large>> {
    pub(super) fn push(&mut self, page: Page) {
        debug_assert!(matches!(
            page.header().space(),
            SpaceKind::Large | SpaceKind::NewLarge
        ));
        self.insert(page);
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&Page) -> bool) {
        self.compact(|page, _| keep(page));
    }

    pub(super) fn drain(&mut self) -> impl Iterator<Item = Page> + '_ {
        self.index.blocks.clear();
        self.pages.drain(..)
    }
}

impl PageArena<Sparse<Old>> {
    #[inline]
    pub(super) fn page(&self, offset: u32) -> &Page {
        self.get(offset).expect("offset outside old pages")
    }

    #[inline]
    pub(super) fn page_mut(&mut self, offset: u32) -> &mut Page {
        let slot = self
            .find(PageNumber::of(offset))
            .expect("offset outside old pages");
        &mut self.pages[slot.0 as usize]
    }

    pub(super) fn push_old(&mut self, page: Page, open: bool) {
        debug_assert_eq!(page.header().space(), SpaceKind::Old);
        let number = PageNumber::of(page.cage_offset());
        let slot = self.insert(page);
        if open {
            self.index.kind.open.push(OpenPage { number, slot });
        }
    }

    pub(super) fn begin_sweep(&mut self) {
        self.index.kind.open.clear();
        for page in &mut self.pages {
            page.begin_sweep();
        }
    }

    /// Finish the sweep and reopen its remaining bump tail under the
    /// very same ownership lookup.
    pub(super) fn finish_sweep(
        &mut self,
        base: u32,
        finish: impl FnOnce(&mut Page) -> usize,
    ) -> usize {
        let number = PageNumber::of(base);
        let slot = self.find(number).expect("swept page");
        let page = &mut self.pages[slot.0 as usize];
        let previous = finish(page);
        if page.bump_remaining() >= super::OPEN_PAGE_MIN_ROOM {
            self.index.kind.open.push(OpenPage { number, slot });
        }
        previous
    }

    pub(super) fn open_count(&self) -> usize {
        self.index.kind.open.len()
    }

    /// A bump probe skips both levels of sparse lookup. Only insertion,
    /// sweep and reaping change the correspondence between numbers and slots.
    #[inline]
    pub(super) fn open_mut(&mut self, index: usize) -> &mut Page {
        let open = &self.index.kind.open[index];
        let page = &mut self.pages[open.slot.0 as usize];
        debug_assert_eq!(page.cage_offset(), open.number.base());
        page
    }

    pub(super) fn close(&mut self, index: usize) {
        self.index.kind.open.swap_remove(index);
    }

    /// A joined sweep supplies exact page bases in worker completion order.
    /// Tombstone their sparse slots in place. No copy, sort, or per-page
    /// search through the list is needed during the dense pass.
    pub(super) fn reap(&mut self, dead: &[u32]) {
        if dead.is_empty() {
            return;
        }
        let before = self.pages.len();
        for &base in dead {
            let number = PageNumber::of(base);
            assert_eq!(base, number.base(), "expected page base");
            let (block, slot) = number.position();
            self.index.blocks[block].as_mut().expect("owned page")[slot] = Slot::EMPTY;
        }
        self.compact(|_, slot| slot.0 != Slot::EMPTY.0);
        if self.pages.len() != before {
            let mut open = std::mem::take(&mut self.index.kind.open);
            open.retain_mut(|entry| {
                let Some(slot) = self.find(entry.number) else {
                    return false;
                };
                entry.slot = slot;
                true
            });
            self.index.kind.open = open;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compressed::Cage;

    #[test]
    fn ownership_follows_compaction_and_excludes_continuation_pages() {
        Cage::ensure_default().unwrap();
        let mut pages = PageArena::<Sparse<Large>>::default();
        let first = Page::new(SpaceKind::Large).unwrap();
        let second = Page::new_spanning(SpaceKind::Large, 2).unwrap();
        let (a, b) = (first.cage_offset(), second.cage_offset());
        pages.push(first);
        pages.push(second);
        pages.retain(|page| page.cage_offset() != a);
        assert!(!pages.owns_region_start(a));
        assert!(pages.owns_region_start(b + 128));
        assert!(!pages.owns_region_start(b + PAGE_SIZE as u32));
        assert!(pages.get(a).is_none());
        assert!(pages.get(b + PAGE_SIZE as u32).is_none());
        assert_eq!(pages.get(b + 128).unwrap().cage_offset(), b);
        drop(pages.drain());
        assert!(!pages.owns_region_start(b));
        assert!(pages.get(b).is_none());
    }

    #[test]
    fn open_slots_follow_reordered_survivors_after_compaction() {
        Cage::ensure_default().unwrap();
        let mut pages = PageArena::<Sparse<Old>>::default();
        let offsets = std::array::from_fn::<_, 4, _>(|_| {
            let page = Page::new(SpaceKind::Old).unwrap();
            let offset = page.cage_offset();
            pages.push_old(page, true);
            offset
        });
        pages.close(0);
        pages.reap(&offsets[1..2]);
        assert_eq!(pages.open_count(), 2);
        assert_eq!(pages.open_mut(0).cage_offset(), offsets[3]);
        assert_eq!(pages.open_mut(1).cage_offset(), offsets[2]);
        assert!(pages.get(offsets[1]).is_none());
        pages.reap(&[offsets[3], offsets[0], offsets[2]]);
        assert!(pages.is_empty());
        assert_eq!(pages.open_count(), 0);
        assert!(pages.index.blocks.is_empty());
    }
}
