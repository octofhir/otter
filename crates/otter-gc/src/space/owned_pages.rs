//! Indexed ownership of old and large cage regions.
//!
//! # Contents
//! - [OwnedPages] keeps allocation order and a sparse page-to-vector index.
//!
//! # Invariants
//! - Only the first page of a spanning region can carry a cell header.
//! - Lookups validate the owning page before touching any candidate memory.
//! - Retaining pages repairs indices when survivors change positions.
//!
//! # See also
//! - [crate::heap::GcHeap::cast_raw_if_type] for the Rust type check.

#![forbid(unsafe_code)]

use crate::page::{PAGE_SIZE, Page};

// Allocate one 256-byte block per occupied 32 MiB of the cage.
const BLOCK: usize = 128;
const _: () = assert!(u32::MAX as usize / PAGE_SIZE < u16::MAX as usize);

#[derive(Default)]
pub(super) struct OwnedPages {
    pages: Vec<Page>,
    index: Vec<Option<Box<[u16; BLOCK]>>>,
}

fn position(offset: u32) -> (usize, usize) {
    let number = offset as usize / PAGE_SIZE;
    (number / BLOCK, number % BLOCK)
}

impl OwnedPages {
    #[inline]
    fn find(&self, offset: u32) -> Option<usize> {
        let (block, slot) = position(offset);
        let index = self.index.get(block)?.as_ref()?[slot] as usize;
        let page = self.pages.get(index)?;
        (page.cage_offset() == offset & !(PAGE_SIZE as u32 - 1)).then_some(index)
    }

    #[inline]
    pub(super) fn contains(&self, offset: u32) -> bool {
        self.find(offset).is_some()
    }

    #[inline]
    pub(super) fn page(&self, offset: u32) -> &Page {
        &self.pages[self.find(offset).expect("offset outside owned pages")]
    }

    #[inline]
    pub(super) fn page_mut(&mut self, offset: u32) -> &mut Page {
        let index = self.find(offset).expect("offset outside owned pages");
        &mut self.pages[index]
    }

    pub(super) fn push(&mut self, page: Page) {
        let (block, slot) = position(page.cage_offset());
        if self.index.len() <= block {
            self.index.resize_with(block + 1, || None);
        }
        let entries = self.index[block].get_or_insert_with(|| Box::new([u16::MAX; BLOCK]));
        entries[slot] = self.pages.len() as u16;
        self.pages.push(page);
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&Page) -> bool) {
        let mut next = 0;
        self.pages.retain(|page| {
            let (block, slot) = position(page.cage_offset());
            let entry = &mut self.index[block].as_mut().expect("owned page")[slot];
            if !keep(page) {
                *entry = u16::MAX;
                return false;
            }
            *entry = next;
            next += 1;
            true
        });
    }

    pub(super) fn drain(&mut self) -> impl Iterator<Item = Page> + '_ {
        self.index.clear();
        self.pages.drain(..)
    }

    pub(super) fn iter_mut(&mut self) -> std::slice::IterMut<'_, Page> {
        self.pages.iter_mut()
    }
}

impl std::ops::Deref for OwnedPages {
    type Target = [Page];

    fn deref(&self) -> &Self::Target {
        &self.pages
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compressed::Cage, page::SpaceKind};

    #[test]
    fn ownership_follows_compaction_and_excludes_continuation_pages() {
        Cage::ensure_default().unwrap();
        let mut pages = OwnedPages::default();
        let first = Page::new(SpaceKind::Large).unwrap();
        let second = Page::new_spanning(SpaceKind::Large, 2).unwrap();
        let (a, b) = (first.cage_offset(), second.cage_offset());
        pages.push(first);
        pages.push(second);
        pages.retain(|page| page.cage_offset() != a);
        assert!(!pages.contains(a));
        assert!(!pages.contains(b + PAGE_SIZE as u32));
        assert_eq!(pages.page_mut(b + 128).cage_offset(), b);
        drop(pages.drain());
        assert!(!pages.contains(b));
    }
}
