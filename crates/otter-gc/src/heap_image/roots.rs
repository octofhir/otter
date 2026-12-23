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
use crate::{
    Gc, SafeTraceable,
    page::{CELL_SIZE, PAGE_SIZE},
};
use std::sync::Arc;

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

const WORDS: usize = PAGE_SIZE / CELL_SIZE / 64;

/// One bitmap per captured region, including only the first page of a
/// spanning region. The directory maps source page indices to bitmap rows.
#[derive(Clone, Debug)]
pub(super) struct ObjectStarts {
    rows: Vec<u16>,
    bits: Vec<u64>,
    owner: Arc<()>,
}

impl ObjectStarts {
    pub(super) fn new(destinations: &[u16]) -> Self {
        let mut count = 0;
        let rows = destinations
            .iter()
            .map(|&page| {
                if page == Relocation::MISSING {
                    return Relocation::MISSING;
                }
                let row = count;
                count += 1;
                row
            })
            .collect();
        Self {
            rows,
            bits: vec![0; usize::from(count) * WORDS],
            owner: Arc::new(()),
        }
    }

    pub(super) fn row(&mut self, index: usize) -> &mut [u64] {
        let base = usize::from(self.rows[index]) * WORDS;
        &mut self.bits[base..base + WORDS]
    }

    pub(super) fn record(row: &mut [u64], within: usize) {
        let cell = within / CELL_SIZE;
        row[cell / 64] |= 1 << (cell % 64);
    }

    pub(super) fn bind(&self, heap: &mut GcHeap) {
        heap.image_owner = Some(self.owner.clone());
    }

    fn contains(&self, heap: &GcHeap, relative: usize) -> bool {
        if !relative.is_multiple_of(CELL_SIZE)
            || !heap
                .image_owner
                .as_ref()
                .is_some_and(|owner| Arc::ptr_eq(owner, &self.owner))
        {
            return false;
        }
        let Some(&row) = self.rows.get(relative / PAGE_SIZE) else {
            return false;
        };
        if row == Relocation::MISSING {
            return false;
        }
        let cell = relative % PAGE_SIZE / CELL_SIZE;
        self.bits[usize::from(row) * WORDS + cell / 64] & (1 << (cell % 64)) != 0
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
        if self
            .starts
            .contains(heap, offset.wrapping_sub(self.first) as usize)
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
        heap.cast_raw_if_type(self.resolve(heap, captured)?)
            .ok_or(ImageError::DanglingSlot { offset: captured.0 })
    }
}
