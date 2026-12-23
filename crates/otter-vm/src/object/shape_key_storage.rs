//! Storage for a shape's flat key table.
//!
//! # Contents
//! - [`ShapeKeysBody`] owns the entry prefix and the atom buckets in one cell.
//!
//! # Invariants
//! - Only the allocator constructs a header, with room for exactly its capacity
//!   of entries and twice as many zeroed buckets. A pending header has no tail.
//! - Only initialized entries are borrowed. Writes require an exclusive body
//!   borrow and publish the new length after initializing the slot.
//!
//! # See also
//! - [`super::shape_keys`] owns tracing, lookup, and transition semantics.

use super::shape_keys::{KeyEntry, ShapeKeysHandle};
use otter_gc::{GcHeap, heap::RootSlotVisitor};

/// Fixed header followed by entries and then the packed atom index.
#[repr(C, align(8))]
pub struct ShapeKeysBody {
    len: u32,
    capacity: u32,
}

const _: () = {
    assert!(align_of::<ShapeKeysBody>() >= align_of::<KeyEntry>());
    assert!(align_of::<ShapeKeysBody>() >= align_of::<u64>());
    assert!(size_of::<KeyEntry>().is_multiple_of(align_of::<u64>()));
};

impl ShapeKeysBody {
    pub(super) const CAPACITY_OFFSET: usize = std::mem::offset_of!(Self, capacity);

    pub(super) fn allocate(
        heap: &mut GcHeap,
        capacity: u32,
        roots: &mut RootSlotVisitor<'_>,
        initialize: impl FnOnce(&mut Self),
    ) -> Result<ShapeKeysHandle, otter_gc::OutOfMemory> {
        assert!(capacity.is_power_of_two() && capacity <= 2 * (u32::from(u16::MAX) + 1));
        let bytes = capacity as usize * (size_of::<KeyEntry>() + 2 * size_of::<u64>());
        heap.alloc_variable_with_roots_initialized(
            Self { len: 0, capacity },
            bytes,
            roots,
            initialize,
        )
    }

    pub(super) fn len(&self) -> u32 {
        self.len
    }

    pub(super) fn capacity(&self) -> u32 {
        self.capacity
    }

    pub(super) fn entries(&self) -> &[KeyEntry] {
        let start = std::ptr::from_ref(self).wrapping_add(1).cast();
        // SAFETY: append initializes exactly the prefix below len.
        unsafe { std::slice::from_raw_parts(start, self.len as usize) }
    }

    pub(super) fn entries_mut(&mut self) -> &mut [KeyEntry] {
        let start = std::ptr::from_mut(self).wrapping_add(1).cast();
        // SAFETY: same prefix, exclusively borrowed with the table.
        unsafe { std::slice::from_raw_parts_mut(start, self.len as usize) }
    }

    pub(super) fn append(&mut self, entry: KeyEntry) {
        assert!(self.len < self.capacity, "key table push past its capacity");
        let start = std::ptr::from_mut(self).wrapping_add(1).cast::<KeyEntry>();
        // SAFETY: the next slot is reserved but not yet part of the prefix.
        unsafe { start.add(self.len as usize).write(entry) };
        self.len += 1;
    }

    pub(super) fn buckets(&self) -> &[u64] {
        let start = std::ptr::from_ref(self).wrapping_add(1).cast::<KeyEntry>();
        let capacity = self.capacity as usize;
        // SAFETY: the allocator zeroes all aligned buckets after the entry bank.
        unsafe { std::slice::from_raw_parts(start.add(capacity).cast(), 2 * capacity) }
    }

    pub(super) fn buckets_mut(&mut self) -> &mut [u64] {
        let start = std::ptr::from_mut(self).wrapping_add(1).cast::<KeyEntry>();
        let capacity = self.capacity as usize;
        // SAFETY: the same initialized bank, exclusively borrowed with the table.
        unsafe { std::slice::from_raw_parts_mut(start.add(capacity).cast(), 2 * capacity) }
    }
}
