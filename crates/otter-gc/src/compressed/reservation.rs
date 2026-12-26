//! Fixed backing storage for compressed heap offsets.
//!
//! # Contents
//! - [Reservation] owns the allocation and locates the aligned cage inside it.
//!
//! # Invariants
//! - Only capacity is reserved. Pages initialize their own memory on demand.
//! - No operation resizes the allocation or borrows its contents as a slice.
//! - Addresses derive from the allocation pointer, retaining its provenance.
//!
//! # See also
//! - [super::Cage] serializes allocation and tracks which pages are in use.

#![forbid(unsafe_code)]

use super::{CAGE_ALIGN_BYTES, CageError, PAGE_SIZE};

pub(super) struct Reservation {
    storage: Vec<u8>,
    start: usize,
    size: usize,
}

impl Reservation {
    pub(super) fn new(size: usize) -> Result<Self, CageError> {
        let capacity = size
            .checked_add(CAGE_ALIGN_BYTES - 1)
            .ok_or(CageError::InvalidSize(size))?;
        let mut storage = Vec::<u8>::new();
        storage
            .try_reserve_exact(capacity)
            .map_err(|_| CageError::AllocFailed)?;
        let start = storage.as_ptr().align_offset(CAGE_ALIGN_BYTES);
        if start >= CAGE_ALIGN_BYTES {
            return Err(CageError::AllocFailed);
        }
        Ok(Self {
            storage,
            start,
            size,
        })
    }

    pub(super) fn page_ptr(&mut self, index: u32) -> *mut u8 {
        let offset = index as usize * PAGE_SIZE;
        assert!(offset < self.size, "page outside cage");
        self.storage.as_mut_ptr().wrapping_add(self.start + offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_owner_preserves_alignment_and_last_page() {
        let mut memory = Reservation::new(3 * PAGE_SIZE).unwrap();
        let base = memory.page_ptr(0);
        assert!(base.addr().is_multiple_of(CAGE_ALIGN_BYTES));
        let mut moved = Box::new(memory);
        assert_eq!(moved.page_ptr(2), base.wrapping_add(2 * PAGE_SIZE));
        assert!(moved.start + moved.size <= moved.storage.capacity());
        assert!(moved.storage.is_empty());
    }

    #[test]
    #[should_panic(expected = "page outside cage")]
    fn alignment_slack_is_not_a_page() {
        Reservation::new(PAGE_SIZE).unwrap().page_ptr(1);
    }
}
