//! Claim, move and publish a nursery cell.
//!
//! # Contents
//! - Atomic claim protocol and one tagged destination for forwarding and tracing.
//! - Initialization of a reserved copy and publication of its location.
//!
//! # Invariants
//! - Only the winner receives the source body. Both reservations are consumed.
//! - The forwarding word is visible only after the initialized copy is released.
//! - The low bit records promotion and never reaches a heap slot.
//!
//! # See also
//! - [`crate::scavenger`] owns page reservations and the tracing queue.

#![forbid(unsafe_code)]

use super::{
    ClaimedCell, FLAG_COPYING, FLAG_FORWARDED, FLAG_YOUNG, GcHeader, HEADER_SIZE, MARK_COLOR_MASK,
    MarkColor, MoveTarget,
};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU8, AtomicU16, Ordering};

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Evacuated(u32);

const _: () = assert!(crate::page::CELL_SIZE.is_multiple_of(2));

impl Evacuated {
    pub(crate) fn new(offset: u32, promoted: bool) -> Self {
        debug_assert_eq!(offset & 1, 0);
        Self(offset | u32::from(promoted))
    }
    pub(crate) fn offset(self) -> u32 {
        self.0 & !1
    }
    pub(crate) fn promoted(self) -> bool {
        self.0 & 1 != 0
    }
}

impl GcHeader {
    /// Return the original flags to the winner, or acquire the winner's publication.
    #[inline]
    pub(super) fn try_claim(&self) -> Option<u8> {
        let flags = &self.flags;
        // Only a published forwarding offset is read after another worker
        // wrote it, so only that path acquires: relaxed loads let a worker
        // overlap the cache misses of consecutive cells. A claimed cell's
        // payload was written before the pause.
        let mut current = flags.load(Ordering::Relaxed);
        loop {
            if current & FLAG_FORWARDED != 0 {
                if current & FLAG_COPYING == 0 {
                    std::sync::atomic::fence(Ordering::Acquire);
                    return None;
                }
                std::hint::spin_loop();
                current = flags.load(Ordering::Relaxed);
                continue;
            }
            match flags.compare_exchange_weak(
                current,
                current | FLAG_FORWARDED | FLAG_COPYING,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(current),
                Err(actual) => current = actual,
            }
        }
    }
}

impl ClaimedCell<'_> {
    pub(crate) fn size(&self) -> usize {
        HEADER_SIZE + self.body.len()
    }
    pub(crate) fn site(&self) -> u16 {
        self.source.allocation_site()
    }

    #[inline]
    pub(crate) fn move_to(self, target: MoveTarget<'_>, marking: bool) -> Evacuated {
        let mut flags = self.flags;
        if target.entry.promoted() {
            flags &= !FLAG_YOUNG;
            if marking {
                flags = (flags & !MARK_COLOR_MASK) | MarkColor::Gray as u8;
            }
        }
        target.header.write(GcHeader {
            type_tag: self.source.type_tag,
            flags: AtomicU8::new(flags),
            site: AtomicU16::new(0),
            size_bytes: self.source.size_bytes,
        });
        target.body.copy_from_slice(self.body);
        self.body[..4].copy_from_slice(&target.entry.0.to_ne_bytes().map(MaybeUninit::new));
        self.source
            .flags
            .store(self.flags | FLAG_FORWARDED, Ordering::Release);
        target.entry
    }
}
