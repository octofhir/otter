//! In-place initialization of unpublished cells and nursery groups.
//!
//! # Contents
//! - [write_cell] installs one header, body and trailing storage.
//! - [CellCarve] lends exclusive nursery space to a fixed group.
//!
//! # Invariants
//! - No safepoint runs between admission and completion. The buffer cursor
//!   advances only over initialized cells, even when a group ends early.
//! - A failed initializer leaves a filler for an already booked page range
//!   and drops the Rust body without registering a second cleanup.
//!
//! # See also
//! - [super::machine] admits groups and retires allocation buffers.

use super::{GcHeap, TrailingInit};
use crate::compressed::{Gc, cage_base};
use crate::header::GcHeader;
use crate::page::CELL_SIZE;
use crate::trace::SafeTraceable;

struct PendingCell<T> {
    header: *mut GcHeader,
    payload: *mut T,
    size: u32,
}

impl<T> Drop for PendingCell<T> {
    fn drop(&mut self) {
        // SAFETY: the guard owns the initialized Rust body and the entire
        // unpublished range until write_cell transfers ownership to the heap.
        unsafe {
            self.header.write(GcHeader::new_free(self.size));
            self.payload.drop_in_place();
        }
    }
}

/// # Safety
/// The caller owns a fresh aligned range at offset of exactly the checked
/// cell size. No reader or collector can observe it until this call returns.
#[inline(always)]
pub(super) unsafe fn write_cell<T: SafeTraceable>(
    offset: u32,
    header: GcHeader,
    value: T,
    extra_bytes: usize,
    tail: TrailingInit,
    initialize: impl FnOnce(&mut T),
) -> (*mut GcHeader, *mut T) {
    let size = header.size_bytes();
    assert!(align_of::<T>() <= CELL_SIZE);
    debug_assert_eq!(size as usize, GcHeap::cell_bytes::<T>(extra_bytes));
    let ptr = cage_base().wrapping_add(offset as usize).cast::<GcHeader>();
    let payload = ptr.wrapping_add(1).cast::<T>();
    // SAFETY: the checked layout fits this exclusively reserved range.
    unsafe {
        ptr.write(header);
        payload.write(value);
        let guard = PendingCell {
            header: ptr,
            payload,
            size,
        };
        tail.prepare(payload, size as usize, extra_bytes);
        initialize(&mut *payload);
        crate::cell_map::debug_check_map_word(payload);
        std::mem::forget(guard);
    }
    (ptr, payload)
}

/// A noncollecting allocation group. The heap cannot move, collect or
/// allocate elsewhere during placement. Unused capacity stays in the LAB.
///
/// ```compile_fail,E0499
/// use otter_gc::GcHeap;
/// fn cannot_collect(heap: &mut GcHeap) {
///     let group = heap.carve(64).unwrap();
///     heap.collect_full(&mut |_| {}).unwrap();
///     assert_eq!(group.remaining(), 64);
/// }
/// ```
#[must_use]
pub struct CellCarve<'heap> {
    heap: &'heap mut GcHeap,
    end: usize,
}

impl GcHeap {
    /// Borrow space for a group that fits the current nursery window.
    /// Admission never collects or publishes unused capacity.
    #[inline(always)]
    pub fn carve(&mut self, aligned: usize) -> Option<CellCarve<'_>> {
        if !self.machine_allocation_ready(aligned) {
            return None;
        }
        Some(CellCarve {
            end: self.lab.top + aligned,
            heap: self,
        })
    }

    /// Install a checked nursery cell before exposing its end to page walks.
    #[inline(always)]
    pub(super) fn initialize_young<T: SafeTraceable>(
        &mut self,
        aligned: usize,
        value: T,
        extra_bytes: usize,
        tail: TrailingInit,
        initialize: impl FnOnce(&mut T),
    ) -> Gc<T> {
        let address = self.lab.top;
        let offset = address as u32;
        assert!(aligned <= self.lab.remaining());
        // SAFETY: the current window exclusively owns this checked cell.
        unsafe {
            write_cell(
                offset,
                GcHeader::new_young(T::TYPE_TAG, aligned as u32),
                value,
                extra_bytes,
                tail,
                initialize,
            )
        };
        if self.trace_table.needs_cleanup(T::TYPE_TAG) {
            self.new_space.track_cleanup(offset);
        }
        self.lab.top = address + aligned;
        // SAFETY: the initialized cell has T's registered type.
        unsafe { Gc::from_offset(offset) }
    }
}

impl<'heap> CellCarve<'heap> {
    /// Read existing cells without allowing a collection.
    pub fn heap(&self) -> &GcHeap {
        self.heap
    }

    /// Release the reservation for post-placement write barriers.
    pub fn finish(self) -> &'heap mut GcHeap {
        self.heap
    }

    /// Bytes still available to this group.
    pub fn remaining(&self) -> usize {
        self.end - self.heap.lab.top
    }

    /// Place a registered body at its final address with a zeroed tail.
    /// Panics before writing if the type is unknown or the cell cannot fit.
    #[inline(always)]
    pub fn place<T: SafeTraceable>(
        &mut self,
        value: T,
        extra_bytes: usize,
        initialize: impl FnOnce(&mut T),
    ) -> Gc<T> {
        let aligned =
            GcHeap::checked_cell_bytes::<T>(extra_bytes).expect("invalid group cell size");
        assert!(
            aligned <= self.remaining(),
            "group cell exceeds reservation"
        );
        assert!(
            self.heap.trace_table.registered_as::<T>(),
            "unregistered group type"
        );
        self.heap.initialize_young(
            aligned,
            value,
            extra_bytes,
            TrailingInit::Zeroed,
            initialize,
        )
    }
}
