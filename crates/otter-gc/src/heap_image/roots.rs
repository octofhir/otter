//! Resolve external image coordinates against the destination heap.
//!
//! # Contents
//! - [ImageOffset] stores inert image data.
//! - [ObjectStarts] records live headers during the existing restore walk.
//!
//! # Invariants
//! - Only a recorded start in the original destination can yield a handle.
//! - The first old-generation sweep revokes the mapping before reclaiming cells.
//! - Internal page fixups may run before the index is complete. Only external
//!   roots and side records use this index after page adoption.
//!
//! # See also
//! - [super::Relocation] for the page translation used by body tracers.

#![forbid(unsafe_code)]

use super::{GcHeap, ImageError, RawGc, Relocation};
use crate::heap::Epoch;
use crate::{
    Gc, SafeTraceable,
    page::{CELL_SIZE, PAGE_SIZE},
};

/// An image coordinate cannot be dereferenced or reported as a live edge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct ImageOffset(pub u32);

impl ImageOffset {
    /// Empty position in a fixed root list.
    pub const NULL: Self = Self(0);

    /// Whether this position has no body.
    pub const fn is_null(self) -> bool {
        self.0 == 0
    }
}

impl From<RawGc> for ImageOffset {
    fn from(handle: RawGc) -> Self {
        Self(handle.offset())
    }
}

/// A compact bitmap for each published prefix. Adjacent directory entries
/// delimit its words. Gaps consume no bits, and a dedicated large region
/// has only one possible start, immediately after the reserved image word.
#[derive(Clone, Debug)]
pub(super) struct ObjectStarts {
    bounds: Vec<u32>,
    bits: Vec<u64>,
    owner: Epoch,
}

impl ObjectStarts {
    pub(super) fn new(map: &Relocation, placed: &[super::PlacedPage<'_>]) -> Self {
        const { assert!((1u64 << 32) / CELL_SIZE as u64 / 64 <= u32::MAX as u64) };
        let mut bounds = vec![0u32; map.destinations.len() + 1];
        for region in placed {
            let page = (region.source.cage_offset - map.first) as usize / PAGE_SIZE;
            let limit = match region.page.header().space() {
                crate::page::SpaceKind::Large => crate::page::PAGE_HEADER_SIZE + CELL_SIZE,
                _ => region.source.bytes.len(),
            };
            bounds[page + 1] = limit.div_ceil(CELL_SIZE * 64) as u32;
        }
        let mut total = 0;
        for bound in &mut bounds {
            total += *bound;
            *bound = total;
        }
        Self {
            bounds,
            bits: vec![0; total as usize],
            owner: Epoch::fresh(),
        }
    }

    pub(super) fn row(&mut self, index: usize) -> &mut [u64] {
        &mut self.bits[self.bounds[index] as usize..self.bounds[index + 1] as usize]
    }

    #[cfg(test)]
    pub(super) fn bitmap_bytes(&self) -> usize {
        size_of_val(self.bits.as_slice())
    }

    pub(super) fn record(row: &mut [u64], within: usize) {
        let cell = within / CELL_SIZE;
        row[cell / 64] |= 1 << (cell % 64);
    }

    pub(super) fn bind(&self, heap: &mut GcHeap) {
        heap.image_owner = Some(self.owner);
    }

    fn contains(&self, heap: &GcHeap, relative: usize) -> bool {
        if !relative.is_multiple_of(CELL_SIZE) || heap.image_owner != Some(self.owner) {
            return false;
        }
        let index = relative / PAGE_SIZE;
        let Some(&end) = self.bounds.get(index + 1) else {
            return false;
        };
        let cell = relative % PAGE_SIZE / CELL_SIZE;
        let word = self.bounds[index] as usize + cell / 64;
        word < end as usize && self.bits[word] & (1 << (cell % 64)) != 0
    }
}

impl Relocation {
    /// Resolve a nonempty root only while the restored pages are intact.
    pub(super) fn resolve(
        &self,
        heap: &GcHeap,
        captured: ImageOffset,
    ) -> Result<RawGc, ImageError> {
        let offset = captured.0;
        if let Some(starts) = &self.starts
            && starts.contains(heap, offset.wrapping_sub(self.first) as usize)
            && let Some(current) = self.relocate(offset)
        {
            return Ok(RawGc(current));
        }
        Err(ImageError::DanglingSlot { offset })
    }

    /// Require the destination's registered Rust type before publishing a handle.
    pub fn handle<T: SafeTraceable>(
        &self,
        heap: &GcHeap,
        captured: ImageOffset,
    ) -> Result<Gc<T>, ImageError> {
        Gc::from_heap(heap, self.resolve(heap, captured)?)
            .ok_or(ImageError::DanglingSlot { offset: captured.0 })
    }
}
