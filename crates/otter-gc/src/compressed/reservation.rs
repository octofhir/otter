//! Anonymous virtual address space for compressed heap offsets.
//!
//! # Contents
//! - [Reservation] owns a fixed mapping and its aligned cage window.
//! - [Backing] keeps the published mapping inaccessible as Rust bytes.
//!
//! # Invariants
//! Only anonymous Unix mappings may be partially remapped. Other hosts
//! keep a fixed allocator reservation with no physical discard. Only the
//! cage window can supply pages. No borrow covers the published mapping.
//!
//! # See also
//! [super::Cage] serializes claims. [super::discard] releases physical pages.

#![forbid(unsafe_code)]

use super::{CAGE_ALIGN_BYTES, CageError, MAX_CAGE_SIZE_BYTES, PAGE_SIZE};
#[cfg(unix)]
use pagealloc::{Protection, buffer::ByteBuffer};

#[cfg(unix)]
type Mapping = ByteBuffer;
#[cfg(not(unix))]
type Mapping = Vec<u8>;

enum Backing {
    Cage(Mapping),
    // Isolated tests publish no handles and can inspect initialized bytes.
    #[cfg(test)]
    Pool(Mapping),
}

impl Backing {
    fn mapping(&mut self) -> &mut Mapping {
        match self {
            Self::Cage(mapping) => mapping,
            #[cfg(test)]
            Self::Pool(mapping) => mapping,
        }
    }
}

pub(super) struct Reservation {
    storage: Backing,
    start: u32,
    pages: u32,
}

impl Reservation {
    pub(super) fn new(size: usize) -> Result<Self, CageError> {
        if size == 0 || size > MAX_CAGE_SIZE_BYTES || !size.is_multiple_of(PAGE_SIZE) {
            return Err(CageError::InvalidSize(size));
        }
        let pages = (size / PAGE_SIZE) as u32;
        #[cfg(unix)]
        let padding = {
            // The mapping is already aligned to the allocation granularity.
            let unit = pagealloc::alloc_granularity();
            if !unit.is_power_of_two() || !PAGE_SIZE.is_multiple_of(unit) {
                return Err(CageError::AllocFailed);
            }
            CAGE_ALIGN_BYTES - unit
        };
        #[cfg(not(unix))]
        let padding = CAGE_ALIGN_BYTES - 1;
        let capacity = size
            .checked_add(padding)
            .ok_or(CageError::InvalidSize(size))?;
        #[cfg(unix)]
        let mapping =
            ByteBuffer::new(capacity, Protection::ReadWrite).map_err(|_| CageError::AllocFailed)?;
        #[cfg(not(unix))]
        let mapping = {
            let mut bytes = Vec::<u8>::new();
            bytes
                .try_reserve_exact(capacity)
                .map_err(|_| CageError::AllocFailed)?;
            bytes
        };
        #[cfg(unix)]
        let ptr = mapping.get_raw().cast::<u8>().as_ptr();
        #[cfg(not(unix))]
        let ptr = mapping.as_ptr();
        // This rejects the usize::MAX alignment failure sentinel too.
        let start = u32::try_from(ptr.align_offset(CAGE_ALIGN_BYTES))
            .map_err(|_| CageError::AllocFailed)?;
        let base = ptr.wrapping_add(start as usize);
        if base.is_null() || base.addr() >> 48 != 0 || start as usize + size > capacity {
            return Err(CageError::AllocFailed);
        }
        Ok(Self {
            storage: Backing::Cage(mapping),
            start,
            pages,
        })
    }

    pub(super) fn page_count(&self) -> u32 {
        self.pages
    }

    pub(super) fn size_bytes(&self) -> usize {
        self.pages as usize * PAGE_SIZE
    }

    pub(super) fn base_ptr(&mut self) -> *mut u8 {
        let base = self.storage.mapping();
        #[cfg(unix)]
        let base = base.get_raw().cast::<u8>().as_ptr();
        #[cfg(not(unix))]
        let base = base.as_mut_ptr();
        base.wrapping_add(self.start as usize)
    }
}

impl super::discard::VacantPages<'_> {
    /// Never borrow the mapping as bytes here, since other heaps can be
    /// accessing disjoint live cells. The range excludes alignment slack.
    pub(super) fn clear(self) -> usize {
        let (owner, bytes) = self.into_parts();
        assert!(
            bytes.start >= PAGE_SIZE && bytes.start < bytes.end && bytes.end <= owner.size_bytes()
        );
        #[cfg(unix)]
        {
            let offset = owner.start as usize;
            let range = offset + bytes.start..offset + bytes.end;
            if owner
                .storage
                .mapping()
                .clear(range, Protection::ReadWrite)
                .is_ok()
            {
                return bytes.len();
            }
        }
        0
    }
}

#[cfg(test)]
impl Reservation {
    /// Standalone pool tests never publish compressed pointers. Use initialized,
    /// page-aligned bytes so the assertions can inspect contents after remapping.
    pub(super) fn for_pool_test(pages: u32) -> Self {
        let len = (pages as usize + 1) * PAGE_SIZE;
        #[cfg(unix)]
        let storage = ByteBuffer::new(len, Protection::ReadWrite).unwrap();
        #[cfg(not(unix))]
        let storage = vec![0u8; len];
        let view: &[u8] = storage.as_ref();
        let start = u32::try_from(view.as_ptr().align_offset(PAGE_SIZE)).unwrap();
        Self {
            storage: Backing::Pool(storage),
            start,
            pages,
        }
    }

    pub(super) fn test_page(&mut self, index: u32) -> &mut [u8] {
        assert!(index < self.pages, "page outside cage");
        let start = self.start as usize + index as usize * PAGE_SIZE;
        let Backing::Pool(storage) = &mut self.storage else {
            panic!("cannot borrow a published cage")
        };
        #[cfg(unix)]
        let storage = storage.get_mut();
        &mut storage[start..start + PAGE_SIZE]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_owner_preserves_alignment_and_last_page() {
        let mut memory = Reservation::new(3 * PAGE_SIZE).unwrap();
        let base = memory.base_ptr();
        assert!(base.addr().is_multiple_of(CAGE_ALIGN_BYTES));
        let mut moved = Box::new(memory);
        assert_eq!(moved.base_ptr(), base);
        assert_eq!(moved.size_bytes(), 3 * PAGE_SIZE);
        let Backing::Cage(mapping) = &moved.storage else {
            unreachable!()
        };
        #[cfg(unix)]
        let capacity = mapping.get_raw().len();
        #[cfg(not(unix))]
        let capacity = mapping.capacity();
        assert!(moved.start as usize + moved.size_bytes() <= capacity);
    }

    #[test]
    #[should_panic(expected = "page outside cage")]
    fn alignment_slack_is_not_a_page() {
        Reservation::for_pool_test(1).test_page(1);
    }
}
