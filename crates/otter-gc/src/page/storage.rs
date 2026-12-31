//! Typed initialization of vacant page storage.
//!
//! # Contents
//! - [Page] keeps the reservation private once its header is live.
//! - [FreshCell] consumes an allocation or evacuation reservation.
//! - [ReservedPage] activates a run or restores an entire image prefix.
//! - [VacantCells] publishes only the filler header.
//!
//! # Invariants
//! A vacancy holds a nonzero cage offset and its exact byte length until
//! projection. It cannot outlive its reservation or leave the issuing thread.
//! Fresh writes never borrow previous occupants. Tail length excludes padding.
//!
//! # See also
//! - [super::extent] validates page-relative geometry before publication.

#![forbid(unsafe_code)]

use super::{
    FreshCell, GcHeader, HEADER_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE, PageHeader, ReservedPage,
    VacantCells, extent,
};
use crate::heap::TailSlot;
use std::{marker::PhantomData, mem::MaybeUninit, num::NonZeroU32};

/// A run with initialized out-of-line metadata and an owned cell extent.
/// The reservation stays private so a live page cannot be initialized again.
pub struct Page {
    run: ReservedPage,
    // A heap may move between threads, but shared header access across
    // threads requires the collector's phase-specific synchronization.
    exclusive: PhantomData<std::cell::Cell<()>>,
}

const _: () = assert!(size_of::<Option<Page>>() == 4);

impl Page {
    /// Current metadata, borrowed for at most the lifetime of this run.
    #[inline]
    pub fn header(&self) -> &PageHeader {
        PageHeader::for_run(&self.run)
    }

    /// Cage offset of the page base.
    #[inline]
    pub fn cage_offset(&self) -> u32 {
        self.run.cage_offset()
    }

    /// Consecutive cage pages this region owns.
    #[inline]
    pub fn span_pages(&self) -> u32 {
        self.run.count()
    }
}

/// Install both fields with one typed write. A tail starts after the
/// complete prefix, including any padding needed by the header.
#[repr(C)]
pub(crate) struct Prefix<T> {
    pub(crate) header: GcHeader,
    pub(crate) fixed: T,
}

/// Fixed payload bytes before the first trailing slot.
pub(crate) const fn fixed_bytes<T>() -> usize {
    size_of::<Prefix<T>>() - HEADER_SIZE
}

/// Fixed records own their arrays. A variable record instead lends a
/// disjoint prefix and typed slice under one reservation.
#[repr(C)]
pub(crate) struct Storage<T, Bank> {
    pub(crate) fixed: T,
    pub(crate) tail: Bank,
}

/// Exact page loans. The slice contains only requested slots, never
/// alignment padding or the start of the following cell.
pub(crate) struct Bank<'a, T, W> {
    pub(crate) fixed: &'a mut T,
    pub(crate) tail: &'a mut [W],
}

/// Permission to initialize one interval, consumed on projection.
pub(crate) struct Vacancy<'a> {
    offset: NonZeroU32,
    len: u32,
    unique: PhantomData<(&'a mut [MaybeUninit<u8>], *mut ())>,
}

const _: () = assert!(size_of::<Option<Vacancy<'_>>>() == 8);

impl<'a> Vacancy<'a> {
    // Each constructor consumes the allocator's proof or borrows a
    // particular run. Coordinates alone cannot issue a vacancy.
    pub(crate) fn records_for(run: crate::heap::RunReservation<'a>) -> Self {
        let (offset, len) = run.into_parts();
        extent::check_reservation(offset, len);
        Self {
            offset: NonZeroU32::new(offset).expect("null run"),
            len: u32::try_from(len).expect("page run"),
            unique: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn capacity<T, W: TailSlot>(&self) -> usize {
        let bytes = (self.len as usize)
            .checked_sub(size_of::<T>())
            .expect("short record");
        assert!(bytes.is_multiple_of(size_of::<W>()));
        bytes / size_of::<W>()
    }

    fn run(run: &'a mut ReservedPage, bytes: usize) -> Self {
        assert!(bytes <= run.count() as usize * PAGE_SIZE);
        Self {
            offset: NonZeroU32::new(run.cage_offset()).expect("page zero is reserved"),
            len: u32::try_from(bytes).expect("run fits in the cage"),
            unique: PhantomData,
        }
    }

    fn filler(cells: VacantCells<'a>) -> Self {
        Self {
            offset: NonZeroU32::new(cells.offset()).expect("filler follows page header"),
            len: HEADER_SIZE as u32,
            unique: PhantomData,
        }
    }

    #[inline(always)]
    pub(super) fn site(&self) -> NonZeroU32 {
        self.offset
    }

    #[inline(always)]
    pub(crate) fn into_extent(self) -> (NonZeroU32, usize) {
        (self.offset, self.len as usize)
    }
}

impl<'a, T, W: TailSlot> FreshCell<'a, T, W> {
    #[inline(always)]
    pub(crate) fn new(reservation: crate::heap::Reservation<'a, T>) -> Self {
        let (offset, aligned, extra) = reservation.into_parts();
        Self::reserved(offset, aligned, extra)
    }

    #[inline(always)]
    fn reserved(offset: u32, aligned: usize, extra: usize) -> Self {
        extent::check_reservation(offset, aligned);
        let vacancy: Vacancy<'a> = Vacancy {
            offset: NonZeroU32::new(offset).expect("cell follows page header"),
            len: u32::try_from(aligned).expect("reservation fits in the cage"),
            unique: PhantomData,
        };
        Self {
            vacancy,
            extra: u32::try_from(extra).expect("tail fits in reservation"),
            layout: PhantomData,
        }
    }
}

impl<'a> FreshCell<'a> {
    /// Only the worker holding the forwarding claim can lend a destination.
    #[inline(always)]
    pub(crate) fn evacuation(grant: crate::heap::scavenger::evacuation::CopyGrant<'a>) -> Self {
        let (offset, aligned) = grant.into_parts();
        Self::reserved(offset, aligned, aligned - HEADER_SIZE)
    }
}

impl VacantCells<'_> {
    pub(super) fn write_filler(self, filler: GcHeader) {
        Vacancy::filler(self)
            .project::<GcHeader, MaybeUninit<u8>>(0)
            .fixed
            .write(filler);
    }
}

impl ReservedPage {
    pub(crate) fn activate(mut self, space: super::SpaceKind) -> Page {
        PageHeader::initialize(&mut self, space, PAGE_HEADER_SIZE, 0);
        Page {
            run: self,
            exclusive: PhantomData,
        }
    }

    pub(crate) fn restore(mut self, image: crate::heap_image::PageRestore<'_>) -> Page {
        let bytes = image.prefix_len(self.count());
        assert!(bytes >= PAGE_HEADER_SIZE);
        let (space, allocated) = image.install(Vacancy::run(&mut self, bytes).bytes());
        PageHeader::initialize(&mut self, space, bytes, allocated);
        Page {
            run: self,
            exclusive: PhantomData,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activating_the_same_run_resets_every_counter_before_publication() {
        use crate::compressed::{CAGE_TEST_LOCK, Cage};
        use crate::page::{PAGE_PAYLOAD_SIZE, SpaceKind};

        let _guard = CAGE_TEST_LOCK.lock().unwrap();
        let _ = Cage::ensure_default();
        let mut nursery = Page::new(SpaceKind::NewFrom).unwrap();
        let base = nursery.cage_offset();
        nursery.bump_alloc(PAGE_PAYLOAD_SIZE).unwrap();
        nursery.mark_survivors();
        nursery.header().account_live_bytes(PAGE_PAYLOAD_SIZE);

        // Keep the reservation so no concurrent heap can acquire this slot
        // between retirement and reuse.
        let old = nursery.run.activate(SpaceKind::Old);
        assert_eq!(old.cage_offset(), base);
        assert_eq!(old.header().space(), SpaceKind::Old);
        assert_eq!(old.header().bump_cursor(), PAGE_HEADER_SIZE);
        assert_eq!(old.header().age_mark(), PAGE_HEADER_SIZE);
        assert_eq!(old.header().allocated_bytes(), 0);
        assert_eq!(old.header().live_bytes(), 0);
    }
}
