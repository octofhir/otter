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

use super::{FLAG_COPYING, FLAG_FORWARDED, FLAG_YOUNG, GcHeader, MARK_COLOR_MASK, MarkColor};
use crate::page::{CELL_SIZE, PAGE_SIZE};

use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, Ordering};

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Evacuated(u32);

// 4 GiB / 256 KiB = 2^14 pages. A destination within the page
// needs 15 bits at 8-byte alignment. The last bit records promotion.
const EXTENT: u32 = PAGE_SIZE as u32 - 1;
const _: () = assert!(PAGE_SIZE == 1 << 18 && CELL_SIZE == 8);

impl Evacuated {
    pub(crate) fn new(offset: u32, promoted: bool) -> Self {
        debug_assert!(offset.is_multiple_of(CELL_SIZE as u32));
        Self(offset | u32::from(promoted))
    }
    pub(crate) fn offset(self) -> u32 {
        self.0 & !1
    }
    pub(crate) fn promoted(self) -> bool {
        self.0 & 1 != 0
    }
}

/// Only a successful CAS can issue this single-use publication right.
#[must_use]
pub(crate) struct ForwardingClaim<'a> {
    source: &'a GcHeader,
    original: u8,
    size: u32,
}

impl GcHeader {
    /// Total cell size, including the header. Ordinary and large live
    /// cells keep their original 32-bit geometry. A nursery source is
    /// still walkable during publication and until the semispace flip.
    #[inline]
    pub fn size_bytes(&self) -> u32 {
        let size = self.size_bytes.load(Ordering::Relaxed);
        if size <= EXTENT {
            return size;
        }
        // If the load saw a packed word, synchronize with its release
        // store before testing the claim bit. The final flag release may
        // still be pending. Large objects never acquire this bit.
        std::sync::atomic::fence(Ordering::Acquire);
        if self.flags.load(Ordering::Relaxed) & FLAG_FORWARDED != 0 {
            size & EXTENT
        } else {
            size
        }
    }

    /// Both callers acquired the winner's final flag release.
    #[inline]
    fn destination(&self) -> Evacuated {
        let page = self.size_bytes.load(Ordering::Relaxed) & !EXTENT;
        let within = u32::from(self.site.load(Ordering::Relaxed));
        Evacuated(page | ((within & !1) << 2) | (within & 1))
    }

    #[inline]
    pub(crate) fn forwarded(&self) -> Option<Evacuated> {
        self.is_forwarded().then(|| self.destination())
    }

    /// Validate the source before locking it. Losing workers skip the
    /// size check and consume the published offset without another poll.
    #[inline]
    pub(crate) fn claim_copy(
        &self,
        page: &crate::page::PageHeader,
        raw: crate::compressed::RawGc,
        minimum: usize,
    ) -> Result<(ForwardingClaim<'_>, usize), Evacuated> {
        self.claim_validated(|size| {
            assert!(size >= minimum, "short nursery prefix");
            page.evacuation_size(raw, size)
        })
    }

    #[inline]
    fn claim_validated(
        &self,
        validate: impl FnOnce(usize) -> usize,
    ) -> Result<(ForwardingClaim<'_>, usize), Evacuated> {
        let mut current = self.flags.load(Ordering::Acquire);
        if current & FLAG_FORWARDED != 0 {
            return Err(self.wait_for_copy(current));
        }
        let size = self.size_bytes();
        let aligned = validate(size as usize);
        assert!(size <= EXTENT);
        loop {
            match self.flags.compare_exchange_weak(
                current,
                current | FLAG_FORWARDED | FLAG_COPYING,
                Ordering::Acquire,
                Ordering::Acquire,
            ) {
                Ok(original) => {
                    return Ok((
                        ForwardingClaim {
                            source: self,
                            original,
                            size,
                        },
                        aligned,
                    ));
                }
                Err(actual) if actual & FLAG_FORWARDED != 0 => {
                    return Err(self.wait_for_copy(actual));
                }
                Err(actual) => current = actual,
            }
        }
    }

    #[inline]
    fn wait_for_copy(&self, mut flags: u8) -> Evacuated {
        while flags & FLAG_COPYING != 0 {
            std::hint::spin_loop();
            flags = self.flags.load(Ordering::Acquire);
        }
        self.destination()
    }
}

impl ForwardingClaim<'_> {
    #[inline]
    pub(crate) fn site(&self) -> u16 {
        self.source.allocation_site()
    }

    #[inline]
    pub(crate) fn publish(self, entry: Evacuated) {
        let within = ((entry.offset() & EXTENT) >> 2) | (entry.0 & 1);
        self.source.site.store(within as u16, Ordering::Relaxed);
        self.source
            .size_bytes
            .store(self.size | (entry.offset() & !EXTENT), Ordering::Release);
        self.source
            .flags
            .store(self.original | FLAG_FORWARDED, Ordering::Release);
    }
}

impl ForwardingClaim<'_> {
    /// Construct the destination without exposing the shared source header.
    #[inline]
    pub(crate) fn destination_header(&self, entry: Evacuated, marking: bool) -> GcHeader {
        let mut flags = self.original;
        if entry.promoted() {
            flags &= !FLAG_YOUNG;
            if marking {
                flags = (flags & !MARK_COLOR_MASK) | MarkColor::Gray as u8;
            }
        }
        GcHeader {
            type_tag: self.source.type_tag,
            flags: AtomicU8::new(flags),
            site: AtomicU16::new(0),
            size_bytes: AtomicU32::new(self.size),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_header_preserves_extent_at_cage_boundaries() {
        for size in [16, 24, crate::page::PAGE_PAYLOAD_SIZE as u32] {
            for offset in [8, EXTENT - 7, EXTENT + 1, (1 << 31) + 8, u32::MAX - 7] {
                for promoted in [false, true] {
                    let h = GcHeader::new_young_at_site(3, size, u16::MAX);
                    let (claim, bytes) = h.claim_validated(|n| n).unwrap();
                    assert_eq!(bytes, size as usize);
                    assert_eq!(claim.site(), u16::MAX);
                    assert_eq!(h.forwarded(), None);
                    let dest = Evacuated::new(offset, promoted);
                    claim.publish(dest);
                    assert_eq!(h.size_bytes(), size);
                    assert_eq!(h.forwarded(), Some(dest));
                    assert!(
                        matches!(h.claim_validated(|_| panic!("validated twice")), Err(found) if found == dest)
                    );
                }
            }
        }
        for size in [PAGE_SIZE as u32, u32::MAX - 7] {
            assert_eq!(GcHeader::new(2, size).size_bytes(), size);
            assert_eq!(GcHeader::new_young(2, size).size_bytes(), size);
        }
    }

    #[test]
    fn competing_visits_see_one_complete_copy() {
        use std::sync::{Barrier, atomic::AtomicUsize};
        let ready = Barrier::new(4);
        let wins = AtomicUsize::new(0);
        let payload = AtomicU32::new(0);
        let header = GcHeader::new_young_at_site(5, 128, 45);
        std::thread::scope(|scope| {
            for i in 1..=4 {
                let (ready, wins, payload, header) = (&ready, &wins, &payload, &header);
                scope.spawn(move || {
                    ready.wait();
                    let copy = match header.claim_validated(|n| n) {
                        Ok((claim, _)) => {
                            wins.fetch_add(1, Ordering::Relaxed);
                            let dest = Evacuated::new((i << 28) | (i << 3), i % 2 == 0);
                            payload.store(dest.0, Ordering::Relaxed);
                            claim.publish(dest);
                            dest
                        }
                        Err(dest) => dest,
                    };
                    assert_eq!(payload.load(Ordering::Relaxed), copy.0);
                    assert_eq!(header.size_bytes(), 128);
                });
            }
        });
        assert_eq!(wins.into_inner(), 1);
    }
}
