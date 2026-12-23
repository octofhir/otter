//! Page ownership checks for erased handles in tenured and large spaces.
//!
//! # Contents
//! - [OwnedPages] keeps the allocation order and a bit for every region start.
//!
//! # Invariants
//! - Only the first page of a spanning region can carry an object header.
//! - Removal clears ownership before releasing a page to the shared cage.
//! - Lookups never read the candidate address.
//!
//! # See also
//! - [crate::heap::GcHeap::cast_raw_if_type] for the Rust type check.

#![forbid(unsafe_code)]

use crate::page::{PAGE_SIZE, Page};

const WORDS: usize = (u32::MAX as usize / PAGE_SIZE + 1) / 64;
type Bitmap = [u64; WORDS];

#[derive(Default)]
pub(super) struct OwnedPages {
    pages: Vec<Page>,
    starts: Option<Box<Bitmap>>,
}

fn bit(offset: u32) -> (usize, u64) {
    let index = offset as usize / PAGE_SIZE;
    (index / 64, 1 << (index % 64))
}

impl OwnedPages {
    #[inline]
    pub(super) fn contains(&self, offset: u32) -> bool {
        let (word, mask) = bit(offset);
        self.starts
            .as_ref()
            .is_some_and(|bits| bits[word] & mask != 0)
    }

    pub(super) fn push(&mut self, page: Page) {
        let (word, mask) = bit(page.cage_offset());
        let bits = self.starts.get_or_insert_with(|| Box::new([0; WORDS]));
        self.pages.push(page);
        bits[word] |= mask;
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&Page) -> bool) {
        self.pages.retain(|page| {
            if keep(page) {
                return true;
            }
            let (word, mask) = bit(page.cage_offset());
            self.starts.as_mut().expect("owned page")[word] &= !mask;
            false
        });
    }

    pub(super) fn drain(&mut self) -> impl Iterator<Item = Page> + '_ {
        if !self.pages.is_empty() {
            self.starts.as_mut().expect("owned pages").fill(0);
        }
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
