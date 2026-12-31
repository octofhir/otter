//! Size-class stacks for reusable old-generation ranges.
//!
//! # Contents
//! - [`OldFreeList`] selects a fitting range using one nonempty-class bitmap.
//! - [`FreeEntry`] transfers exclusive range ownership to the linear allocator.
//!
//! # Invariants
//! - Range metadata lives outside the cage. The list never touches page memory.
//! - Each range belongs to exactly one list or to the active allocation area.
//! - Filler headers remain intact and walkable while ranges are listed.
//! - A request probes its own class's head, then the smallest nonempty larger
//!   class. Larger classes guarantee a fit; no operation scans a list or sorts
//!   holes. A smaller head stays available for a later smaller request.
//! - Clearing before sweep removes all entries without reading dead pages.
//!
//! # See also
//! - `super::OldSpace` owns pages and consumes ranges through a linear area.

#![forbid(unsafe_code)]

use crate::page::{CELL_SIZE, PAGE_PAYLOAD_SIZE};

const MIN_BYTES: usize = 32;
const DOUBLING_MIN: usize = 256;
const PRECISE_COUNT: usize = (DOUBLING_MIN - MIN_BYTES) / CELL_SIZE;
const DOUBLING_COUNT: usize = 10;
const CLASS_COUNT: usize = PRECISE_COUNT + DOUBLING_COUNT;
const _: () = assert!(CLASS_COUNT < u64::BITS as usize);

/// A filler-capped range transferred from a list to its exclusive consumer.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct FreeEntry {
    pub(super) offset: u32,
    pub(super) size: u32,
}

static_assertions::assert_not_impl_any!(FreeEntry: Clone, Copy);
static_assertions::assert_eq_size!(FreeEntry, u64);

impl FreeEntry {
    /// A successful split consumes the original ticket. Only the suffix
    /// can be returned to the allocator; the allocated prefix leaves it.
    #[inline]
    pub(super) fn consume(self, len: usize) -> (u32, Option<Self>) {
        assert!(len != 0 && len.is_multiple_of(CELL_SIZE));
        let rest = (self.size as usize)
            .checked_sub(len)
            .expect("free range fits");
        let suffix = (rest != 0).then(|| Self {
            offset: self
                .offset
                .checked_add(len as u32)
                .expect("suffix inside cage"),
            size: rest as u32,
        });
        (self.offset, suffix)
    }
}

/// Only occupied classes allocate storage. Sweeps reuse their capacity.
pub(super) struct OldFreeList {
    classes: [Vec<FreeEntry>; CLASS_COUNT],
    nonempty: u64,
}

impl Default for OldFreeList {
    fn default() -> Self {
        Self {
            classes: std::array::from_fn(|_| Vec::new()),
            nonempty: 0,
        }
    }
}

impl OldFreeList {
    fn class_of(size: usize) -> usize {
        if size < DOUBLING_MIN {
            (size - MIN_BYTES) / CELL_SIZE
        } else {
            PRECISE_COUNT + (size.ilog2() - DOUBLING_MIN.ilog2()) as usize
        }
    }

    pub(super) fn clear(&mut self) {
        while self.nonempty != 0 {
            let class = self.nonempty.trailing_zeros() as usize;
            self.classes[class].clear();
            self.nonempty &= self.nonempty - 1;
        }
    }

    /// Whether no range is listed.
    pub(super) fn is_empty(&self) -> bool {
        self.nonempty == 0
    }

    /// Relinquish a dead range to this list. Tiny fillers remain unlisted.
    pub(super) fn push(&mut self, offset: u32, size: usize) {
        assert!(size.is_multiple_of(CELL_SIZE) && size <= PAGE_PAYLOAD_SIZE);
        if size < MIN_BYTES {
            return;
        }
        let class = Self::class_of(size);
        self.classes[class].push(FreeEntry {
            offset,
            size: size as u32,
        });
        self.nonempty |= 1u64 << class;
    }

    pub(super) fn take(&mut self, size: usize) -> Option<FreeEntry> {
        debug_assert!(size.is_multiple_of(CELL_SIZE));
        if self.nonempty == 0 || size > PAGE_PAYLOAD_SIZE {
            return None;
        }
        let start = Self::class_of(size.max(MIN_BYTES));
        let class = if self.classes[start]
            .last()
            .is_some_and(|entry| entry.size as usize >= size)
        {
            start
        } else {
            let larger = self.nonempty & (u64::MAX << (start + 1));
            if larger == 0 {
                return None;
            }
            larger.trailing_zeros() as usize
        };
        let entries = &mut self.classes[class];
        let entry = entries.pop().expect("bitmap names a nonempty class");
        if entries.is_empty() {
            self.nonempty &= !(1u64 << class);
        }
        debug_assert!(entry.size as usize >= size);
        Some(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_classes_and_bitmap_skip_empty_classes() {
        let mut list = OldFreeList::default();
        let a = 4096;
        list.push(a, 64);
        let b = 8192;
        list.push(b, 72);
        let c = 12288;
        list.push(c, 4096);
        assert_eq!(
            list.take(64),
            Some(FreeEntry {
                offset: a,
                size: 64
            })
        );
        assert_eq!(
            list.take(64),
            Some(FreeEntry {
                offset: b,
                size: 72
            })
        );
        assert_eq!(
            list.take(64),
            Some(FreeEntry {
                offset: c,
                size: 4096
            })
        );
        assert!(list.take(64).is_none());
        assert_eq!(list.nonempty, 0);
    }

    #[test]
    fn undersized_head_stays_available_without_scanning() {
        let mut list = OldFreeList::default();
        let a = 4096;
        list.push(a, 904);
        let b = 8192;
        list.push(b, 520);
        let c = 12288;
        list.push(c, 1024);
        assert_eq!(list.take(704).unwrap().offset, c);
        assert!(list.take(704).is_none());
        assert_eq!(list.take(520).unwrap().offset, b);
        assert_eq!(list.take(704).unwrap().offset, a);
        assert_eq!(list.nonempty, 0);
    }

    #[test]
    fn clearing_forgets_every_class_and_allows_reuse() {
        let mut list = OldFreeList::default();
        list.push(64, 64);
        list.push(128, 256);
        list.clear();
        assert!(list.is_empty());
        list.push(512, 264);
        assert_eq!(list.take(256).unwrap().offset, 512);
        assert!(list.take(64).is_none());
    }

    #[test]
    fn all_aligned_sizes_fit_their_class() {
        let mut list = OldFreeList::default();
        let offset = 64;
        for size in (CELL_SIZE..=PAGE_PAYLOAD_SIZE).step_by(CELL_SIZE) {
            list.push(offset, size);
            if size < MIN_BYTES {
                assert!(list.take(CELL_SIZE).is_none());
            } else {
                assert_eq!(
                    list.take(size),
                    Some(FreeEntry {
                        offset,
                        size: size as u32
                    })
                );
            }
        }
    }
}
