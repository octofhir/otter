//! Fixed pages of shape keys and packed atom buckets.
//!
//! # Contents
//! - [ShapeKeysBody] owns both arrays and traces the preceding full page.
//!
//! # Invariants
//! - Pages store absolute slot numbers in buckets. Only a partial last page
//!   can grow. Forks share full pages and copy only their last live prefix.
//! - Spare records are valid, edge-free Rust values with a zero image.
//!
//! # See also
//! - [super::shape_keys] owns transition and lookup semantics.

#![forbid(unsafe_code)]
use super::shape_keys::{KeyEntry, SHAPE_KEYS_BODY_TYPE_TAG, ShapeKeysHandle};
use otter_gc::{BodyTracer, GcHeap, heap::PendingRoots};

pub(super) const PAGE: usize = 16;

/// One fixed-size part of a shape lineage's property directory.
#[repr(C)]
pub struct ShapeKeysBody {
    pub(super) previous: ShapeKeysHandle,
    base: u16,
    used: u16,
    entries: [KeyEntry; PAGE],
    buckets: [u64; PAGE * 2],
}

impl otter_gc::SafeTraceable for ShapeKeysBody {
    otter_gc::image_scalars!(previous,base,used,entries,buckets; |_body,tail|{debug_assert!(tail.is_empty());});
    const IMAGE_TRACE_ONCE: bool = true;
    const TYPE_TAG: u8 = SHAPE_KEYS_BODY_TYPE_TAG;
    #[inline]
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.previous);
        for entry in self.entries_mut() {
            entry.key.trace(visitor);
            visitor.handle(&mut entry.owner);
        }
    }
}

impl ShapeKeysBody {
    pub(super) const BUCKETS: usize = std::mem::offset_of!(Self, buckets);
    pub(super) const PREVIOUS: usize = std::mem::offset_of!(Self, previous);
    #[cfg(test)]
    pub(super) const ENTRIES: usize = std::mem::offset_of!(Self, entries);
    pub(super) fn allocate(
        heap: &mut GcHeap,
        base: u32,
        roots: &mut PendingRoots<'_>,
        initialize: impl FnOnce(&mut Self, otter_gc::InitRead<'_>),
    ) -> Result<ShapeKeysHandle, otter_gc::OutOfMemory> {
        let spare = KeyEntry {
            key: super::shape_body::ShapeKey::NULL,
            atom: crate::property_atom::AtomId::from_global(0),
            flags: super::descriptor::PropertyFlags::from_bits(0),
            is_accessor: false,
            owner: super::shape_body::ShapeHandle::null(),
        };
        heap.alloc_variable_with_roots_initialized(
            Self {
                previous: ShapeKeysHandle::null(),
                base: base.try_into().expect("shape slot overflow"),
                used: 0,
                entries: [spare; PAGE],
                buckets: [0; PAGE * 2],
            },
            0,
            roots,
            initialize,
        )
    }
    pub(super) fn base(&self) -> u32 {
        self.base.into()
    }
    pub(super) fn len(&self) -> u32 {
        self.base() + u32::from(self.used)
    }
    pub(super) fn capacity(&self) -> u32 {
        self.base() + PAGE as u32
    }
    pub(super) fn entries(&self) -> &[KeyEntry] {
        &self.entries[..self.used as usize]
    }
    pub(super) fn entries_mut(&mut self) -> &mut [KeyEntry] {
        &mut self.entries[..self.used as usize]
    }
    pub(super) fn append(&mut self, entry: KeyEntry) {
        self.entries[self.used as usize] = entry;
        self.used += 1;
    }
    pub(super) fn buckets(&self) -> &[u64] {
        &self.buckets
    }
    pub(super) fn buckets_mut(&mut self) -> &mut [u64] {
        &mut self.buckets
    }
}
