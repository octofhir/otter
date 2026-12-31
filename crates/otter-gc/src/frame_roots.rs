//! Typed root forwarding during a nursery collection.
//!
//! # Contents
//! - [`RootRelocator`] forwards strong edges without exposing owner addresses.
//!
//! # Invariants
//! - Only the collector constructs a pass and borrows its temporary cells.
//! - The owner rebuilds each typed handle or tagged word after forwarding.
//!
//! # See also
//! - [`crate::RootTrace`] and [`crate::GcHeap::with_frame_roots`].

#![forbid(unsafe_code)]

use crate::GcEdge;
use crate::compressed::RawGc;
use std::cell::Cell;

/// A synchronous nursery forwarding pass. Only the collector can create one.
/// The worker sees a temporary cell, never the owner's slot or tagged word.
pub struct RootRelocator<'a> {
    visit: &'a mut dyn FnMut(&Cell<RawGc>),
}

impl<'a> RootRelocator<'a> {
    pub(crate) fn new(visit: &'a mut dyn FnMut(&Cell<RawGc>)) -> Self {
        Self { visit }
    }

    /// Lend the active relocation pass to a nested root walk. The shorter
    /// borrow prevents either walker retaining access after the pause.
    #[inline]
    pub fn reborrow(&mut self) -> RootRelocator<'_> {
        RootRelocator {
            visit: &mut *self.visit,
        }
    }

    /// Return the current offset of a classified strong edge. Typed handles
    /// and VM tagged words rebuild their own representations from this copy.
    #[doc(hidden)]
    #[inline]
    pub fn forward(&mut self, edge: GcEdge) -> u32 {
        let target = Cell::new(edge.raw());
        (self.visit)(&target);
        target.get().0
    }
}
