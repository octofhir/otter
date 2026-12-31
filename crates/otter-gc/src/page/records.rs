//! Homogeneous records within an exclusive page interval.
//!
//! # Contents
//! - [Storage] owns the initialized prefix and its inline array.
//! - [RecordPage] hands out disjoint slots by splitting a Rust slice.
//! - [inline_offset] supplies the physical tail address to native code.
//!
//! # Invariants
//! Every record has the same aligned stride. Only the unpublished suffix
//! remains borrowed by the page. A worker never borrows a published prefix
//! through the reservation. The header stays separate during forwarding.
//!
//! # See also
//! [crate::heap::CellCarve] controls admission and publication.

#![forbid(unsafe_code)]

use super::{CELL_SIZE, Installed, Prefix, Storage, Vacancy};
use crate::{SafeTraceable, header::GcHeader, heap::TailSlot};
use std::{mem::MaybeUninit, num::NonZeroU32};

// Common inline capacities in native slots. Installation dispatches on
// the writer's element count. Evacuation uses opaque aligned words.
macro_rules! record_length {
    ($count:expr, $array:ident, $variable:expr) => {
        match $count {
            0 => $array!(0),
            1 => $array!(1),
            2 => $array!(2),
            3 => $array!(3),
            4 => $array!(4),
            5 => $array!(5),
            6 => $array!(6),
            7 => $array!(7),
            8 => $array!(8),
            9 => $array!(9),
            10 => $array!(10),
            12 => $array!(12),
            14 => $array!(14),
            16 => $array!(16),
            18 => $array!(18),
            20 => $array!(20),
            24 => $array!(24),
            28 => $array!(28),
            32 => $array!(32),
            36 => $array!(36),
            48 => $array!(48),
            64 => $array!(64),
            _ => $variable,
        }
    };
}

pub(crate) use record_length;

/// Header-relative start of the physical array, independent of capacity.
/// Layouts with implicit padding between prefix and array cannot be used.
pub const fn inline_offset<T: SafeTraceable, W: TailSlot>() -> u32 {
    let offset = std::mem::offset_of!(Storage<Prefix<T>, [W; 0]>, tail);
    assert!(offset == size_of::<Prefix<T>>());
    assert!(offset <= u32::MAX as usize);
    offset as u32
}

pub(crate) struct RecordPage<'a, T, W, const N: usize> {
    next: u32,
    slots: &'a mut [MaybeUninit<Storage<Prefix<T>, [W; N]>>],
}

impl<'a, T: SafeTraceable, W: TailSlot, const N: usize> RecordPage<'a, T, W, N> {
    #[inline(always)]
    pub(crate) fn new(vacancy: Vacancy<'a>) -> Self {
        let next = vacancy.site().get();
        Self {
            next,
            slots: vacancy.records(),
        }
    }

    #[inline(always)]
    pub(crate) fn push(
        &mut self,
        header: GcHeader,
        body: T,
        tail: [W; N],
        used: usize,
    ) -> Installed<'a, T, W> {
        assert!(CELL_SIZE.is_multiple_of(align_of::<Storage<Prefix<T>, [W; N]>>()));
        assert!(
            size_of::<Storage<Prefix<T>, [W; N]>>() == size_of::<Prefix<T>>() + size_of::<[W; N]>()
        );
        let site = NonZeroU32::new(self.next).expect("record outside page");
        let stride = size_of::<Storage<Prefix<T>, [W; N]>>() as u32;
        assert_eq!(header.size_bytes(), stride);
        assert!(used <= N);
        let slot = self.slots.split_off_first_mut().expect("full record page");
        // A run may end exactly at the end of the compressed address space.
        self.next = self.next.wrapping_add(stride);
        let record = slot.write(Storage {
            fixed: Prefix {
                header,
                fixed: body,
            },
            tail,
        });
        Installed {
            site,
            owner: crate::trace::PayloadOwner::new(&mut record.fixed, &mut record.tail[..used]),
        }
    }
}

impl<'a> Vacancy<'a> {
    /// One physical array for a common capacity. The initializer only sees
    /// requested slots, even when another slot fits in the padding.
    #[inline(always)]
    pub(super) fn place<T: SafeTraceable, W: TailSlot>(
        self,
        extra: usize,
        header: GcHeader,
        value: T,
    ) -> Installed<'a, T, W> {
        if T::INLINE_RECORD {
            let count = self.capacity::<Prefix<T>, W>();
            assert!(size_of::<Prefix<T>>().is_multiple_of(align_of::<W>()));
            assert!(extra.is_multiple_of(size_of::<W>()));
            let used = extra / size_of::<W>();
            assert!(used <= count, "short inline record");
            macro_rules! array {
                ($n:literal) => {{
                    let mut page = RecordPage::<T, W, $n>::new(self);
                    return page.push(header, value, W::fresh_array(used), used);
                }};
            }
            record_length!(count, array, ());
        }
        let site = self.site();
        let storage = self.project::<Prefix<T>, W>(extra);
        let prefix = storage.fixed.write(Prefix {
            header,
            fixed: value,
        });
        let owner = crate::trace::PayloadOwner::new(prefix, storage.tail);
        Installed { site, owner }
    }
}
