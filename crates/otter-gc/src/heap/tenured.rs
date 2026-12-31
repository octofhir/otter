//! Site-attributed placement: tagged young cells and the old-space buffer.
//!
//! # Contents
//! - [`SitePlacement`] — where one site-attributed allocation lands.
//! - Allocation at a tracked site, with zeroed or caller-initialized
//!   trailing storage.
//! - The old-space linear allocation buffer generated code and the runtime
//!   share for tenured sites: refill, publication into its page, retirement.
//!
//! # Invariants
//! - Only a young cell carries a site tag, and only a tracking site tags.
//! - The old buffer exists only while plain machine allocation is legal: never
//!   under stress or during bootstrap tenuring. During marking, the
//!   whole window counts as live and new cells are born black.
//! - The whole buffer is booked on its page and against the cap at refill.
//!   Its unused tail always starts with a free filler after a sync or a
//!   retirement; retirement returns that tail to the page and free list and
//!   refunds it to the cap.
//! - An old cell records every young child it was initialized with in the
//!   remembered set before any collection can observe it.
//!
//! # See also
//! - [`crate::pretenuring`] owns survival feedback and decisions.
//! - [`crate::scavenger`] counts and clears site tags.

use super::initialize::CellLayout;
use super::{GcHeap, PendingRoots};
use crate::compressed::{Gc, cage_base};
use crate::lab::LinearAllocationArea;
use crate::oom::OutOfMemory;
use crate::page::{CELL_SIZE, LARGE_OBJECT_THRESHOLD};
use crate::trace::SafeTraceable;

/// Bytes one old-space buffer refill asks for beyond the requesting cell.
pub const OLD_LAB_BYTES: usize = 32 * 1024;

/// Where one site-attributed allocation lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SitePlacement {
    /// The nursery, tagged with a tracking site (zero: untagged).
    Young(u16),
    /// Old space directly.
    Old,
}

impl GcHeap {
    /// The isolate's allocation sites.
    #[must_use]
    pub fn allocation_sites(&self) -> &crate::pretenuring::AllocationSites {
        &self.allocation_sites
    }

    /// Mutable access to the isolate's allocation sites.
    pub fn allocation_sites_mut(&mut self) -> &mut crate::pretenuring::AllocationSites {
        &mut self.allocation_sites
    }

    /// [`Self::alloc_trailing_with_roots_initialized`] for an allocation site.
    ///
    /// A young cell of a tracking site is tagged and counted as created; a
    /// tenured site's cell is born old with its young children remembered.
    ///
    /// # Errors
    ///
    /// Same as [`Self::alloc`].
    pub fn alloc_trailing_at_site_with_roots_initialized<T: SafeTraceable>(
        &mut self,
        value: T,
        extra_bytes: usize,
        placement: SitePlacement,
        external_visit: &mut PendingRoots<'_>,
        initialize: impl FnOnce(&mut T, super::InitRead<'_>),
    ) -> Result<Gc<T>, OutOfMemory> {
        self.alloc_trailing_at_site(value, extra_bytes, placement, external_visit, initialize)
    }

    pub(super) fn alloc_trailing_at_site<T: SafeTraceable>(
        &mut self,
        value: T,
        extra_bytes: usize,
        placement: SitePlacement,
        external_visit: &mut PendingRoots<'_>,
        initialize: impl super::Initialize<T>,
    ) -> Result<Gc<T>, OutOfMemory> {
        match placement {
            SitePlacement::Young(site) => self.alloc_trailing_with_roots_inner(
                value,
                extra_bytes,
                site,
                external_visit,
                initialize,
            ),
            SitePlacement::Old => {
                self.alloc_tenured_trailing(value, extra_bytes, external_visit, initialize)
            }
        }
    }

    fn alloc_tenured_trailing<T: SafeTraceable>(
        &mut self,
        mut value: T,
        extra_bytes: usize,
        external_visit: &mut PendingRoots<'_>,
        initialize: impl super::Initialize<T>,
    ) -> Result<Gc<T>, OutOfMemory> {
        if !self.trace_table.registered_as::<T>() {
            self.register_traceable::<T>();
        }
        let layout = CellLayout::<T>::new(extra_bytes)?;
        let aligned = layout.bytes();
        if aligned <= LARGE_OBJECT_THRESHOLD && aligned <= self.old_lab.remaining() {
            return Ok(self.publish_old_lab_cell(layout, value, initialize));
        }
        let mut allocation_roots = |visitor: &mut crate::BodyTracer<'_>| {
            external_visit(visitor);
            // The payload is still on the stack. Its tail does not exist.
            value.trace_pending_slots_safe(visitor);
        };
        // Old growth answers to the old-generation limit, a large body's
        // page included.
        if aligned > LARGE_OBJECT_THRESHOLD || self.machine_allocation_allowed() {
            self.maybe_major_gc(&mut allocation_roots)?;
        }
        if aligned <= LARGE_OBJECT_THRESHOLD
            && self.machine_allocation_allowed()
            && self.refill_old_lab(aligned)
        {
            return Ok(self.publish_old_lab_cell(layout, value, initialize));
        }
        self.alloc_old_with_roots_inner(value, true, extra_bytes, external_visit, initialize)
    }

    /// Retire the old buffer and carve a fresh one holding at least
    /// `aligned` bytes. Never collects; `false` leaves the buffer empty.
    pub(super) fn refill_old_lab(&mut self, aligned: usize) -> bool {
        self.retire_old_lab();
        self.help_old_sweep();
        if !self.machine_allocation_allowed() {
            return false;
        }
        let mut extent = OLD_LAB_BYTES.max(aligned);
        if self.max_heap_bytes != 0 {
            self.drain_shared_external_releases();
            let mut available = self.max_heap_bytes.saturating_sub(self.tracked_bytes);
            if available < aligned as u64 && self.is_sweeping() {
                // The cap charges a sweep's dead cells until it ends.
                self.complete_old_sweep();
                available = self.max_heap_bytes.saturating_sub(self.tracked_bytes);
            }
            extent = (extent as u64).min(available) as usize & !(CELL_SIZE - 1);
            if extent < aligned {
                return false;
            }
        }
        // Any swept hole the request fits serves as the buffer, as it would
        // for a direct old allocation.
        let Ok((offset, extent)) = self.old_space.take_lab(aligned, extent, extent) else {
            return false;
        };
        if self.max_heap_bytes != 0 {
            self.tracked_bytes += extent as u64;
            self.old_lab_charged = extent as u64;
        }
        let start = cage_base() as usize + offset as usize;
        self.old_lab =
            LinearAllocationArea::for_old(start, start + extent, self.marking.is_marking());
        self.publish_old_tail(self.marking.is_marking());
        true
    }

    /// Cap the old buffer's unused tail with a free filler, so a page walk
    /// sees exactly the cells handed out so far. The buffer stays live.
    pub(super) fn sync_old_lab(&self) {
        self.publish_old_tail(false);
    }

    fn publish_old_tail(&self, charge_black_buffer: bool) {
        crate::space::VacantRange::publish_lab(self, charge_black_buffer);
    }

    /// The unallocated range, paired with the space that still owns it.
    pub(crate) fn active_old_lab(&self) -> Option<(&crate::space::OldSpace, u32, usize)> {
        let LinearAllocationArea { top, limit, .. } = self.old_lab;
        assert!(top <= limit);
        if top == limit {
            return None;
        }
        let offset = top
            .checked_sub(cage_base().addr())
            .and_then(|start| u32::try_from(start).ok())
            .expect("old buffer inside cage");
        Some((&self.old_space, offset, limit - top))
    }

    /// Publish the old buffer and return its unused tail to its page, the
    /// free list and the cap.
    pub(super) fn retire_old_lab(&mut self) {
        let LinearAllocationArea { top, limit, .. } = self.old_lab;
        if limit == 0 {
            return;
        }
        let unused = limit - top;
        if unused != 0 {
            let offset = (top - cage_base() as usize) as u32;
            // The page booked the whole buffer at refill.
            self.old_space.return_lab(offset, unused);
        }
        if self.old_lab_charged != 0 {
            self.tracked_bytes = self.tracked_bytes.saturating_sub(unused as u64);
            self.old_lab_charged = 0;
        }
        self.old_lab = LinearAllocationArea::EMPTY;
    }
}

#[cfg(test)]
#[path = "tenured_tests.rs"]
mod tests;
