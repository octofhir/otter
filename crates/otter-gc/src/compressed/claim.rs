//! Exclusive ownership of a contiguous set of cage pages.
//!
//! # Contents
//! [ReservedPage] claims one run or a batch of standalone pages.
//!
//! # Invariants
//! Page zero stays reserved for null. Only successful allocation under
//! the global cage lock creates a claim. Activation moves the claim into
//! a page, so cancellation and normal retirement have one release path.
//!
//! # See also
//! [crate::page::Page] owns the claim after header initialization.

#![forbid(unsafe_code)]

use super::{CAGE_GUARD, Cage, MAX_CAGE_SIZE_BYTES, PAGE_SIZE};
use std::num::NonZeroU16;

/// The first page index and span both fit below the cage page count.
/// Zero in either field is invalid, including for an untouched reservation.
pub(crate) struct ReservedPage {
    first: NonZeroU16,
    count: NonZeroU16,
}

const _: () = assert!(MAX_CAGE_SIZE_BYTES / PAGE_SIZE <= u16::MAX as usize);
const _: () = assert!(size_of::<Option<ReservedPage>>() == 4);

impl ReservedPage {
    /// Atomically claim all promotion slots before forwarding any objects.
    /// An exhausted cage is left unchanged.
    pub(crate) fn reserve_many(count: usize) -> Option<Vec<Self>> {
        let mut guard = CAGE_GUARD.lock().expect("cage mutex poisoned");
        let cage = guard.as_mut().expect("cage not initialised");
        if cage.available_pages() < count {
            return None;
        }
        let mut pages = Vec::with_capacity(count);
        for _ in 0..count {
            pages.push(Self::take(cage, NonZeroU16::MIN).expect("availability checked above"));
        }
        Some(pages)
    }

    /// Claim a nonempty contiguous run. A single page prefers retained memory.
    pub(crate) fn spanning(count: u32) -> Option<Self> {
        let count = NonZeroU16::new(u16::try_from(count).ok()?)?;
        let mut guard = CAGE_GUARD.lock().expect("cage mutex poisoned");
        let cage = guard.as_mut().expect("cage not initialised");
        Self::take(cage, count)
    }

    fn take(cage: &mut Cage, count: NonZeroU16) -> Option<Self> {
        let index = cage.take_run(u32::from(count.get()))?;
        let first = u16::try_from(index).expect("page index fits the cage");
        let first = NonZeroU16::new(first).expect("page zero is reserved");
        Some(Self { first, count })
    }

    pub(crate) fn cage_offset(&self) -> u32 {
        u32::from(self.first.get()) * PAGE_SIZE as u32
    }

    pub(crate) fn count(&self) -> u32 {
        u32::from(self.count.get())
    }
}

impl Drop for ReservedPage {
    fn drop(&mut self) {
        let first = u32::from(self.first.get());
        let count = self.count();
        let mut guard = CAGE_GUARD.lock().expect("cage mutex poisoned");
        let cage = guard.as_mut().expect("cage not initialised");
        cage.release_run(first, count);
    }
}
