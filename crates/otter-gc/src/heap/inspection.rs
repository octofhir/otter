//! Heap page census, snapshot walks and restored-page adoption.
//!
//! # Contents
//! - Raw type guards and stopped live-object/slot walks.
//! - Census space order, page geometry and image page ownership.
//!
//! # Invariants
//! - Walks synchronize allocation windows and require completed sweeps.
//! - Image-page adoption invalidates the all-white assumption before marking.
//!
//! # See also
//! - [`crate::heap_image`].

use super::GcHeap;
use crate::compressed::{Gc, RawGc};
use crate::header::GcHeader;
use crate::page::{PAGE_HEADER_SIZE, page_base_from_offset};
use crate::trace::SafeTraceable;

impl GcHeap {
    /// Check page ownership before touching the candidate header. Nursery
    /// pages are bounded and only the active semispace is addressable.
    /// This cannot identify reuse of an offset in the same live region.
    #[inline]
    fn owns_region(&self, raw: RawGc) -> bool {
        let offset = raw.offset();
        if raw.is_null() {
            return false;
        }
        if self.old_space.owns_region_start(offset)
            || self.large_space.owns_region_start(offset)
            || self.young_large_space.owns_region_start(offset)
        {
            return true;
        }
        let base = page_base_from_offset(offset);
        self.new_space
            .from_pages()
            .iter()
            .any(|page| page.base_ptr() == base)
    }

    /// Type tag for a current object on an active page of this heap.
    #[doc(hidden)]
    #[must_use]
    pub fn raw_type_tag(&self, raw: RawGc) -> Option<u8> {
        if !self.owns_region(raw) {
            return None;
        }
        raw.header_type_tag()
    }

    /// Check the registered Rust type as well as the tag. A different
    /// type can declare the same tag without being registered here.
    /// Reject foreign regions and inactive semispaces. The caller must still
    /// root the target and reload it after a move or a sweep.
    #[doc(hidden)]
    #[must_use]
    pub fn cast_raw_if_type<T: SafeTraceable>(&self, raw: RawGc) -> Option<Gc<T>> {
        if !self.trace_table.registered_as::<T>() || self.raw_type_tag(raw)? != T::TYPE_TAG {
            return None;
        }
        // SAFETY: this live object has the tag registered for exactly T.
        Some(unsafe { raw.cast::<T>() })
    }

    /// Iterate every live object in every space (debug / snapshot
    /// hook). Used by [`crate::devtools_snapshot`] and tests.
    ///
    /// # Safety
    ///
    /// Must run under STW pause; visitor must not allocate.
    pub unsafe fn for_each_live_object<F>(&self, mut visitor: F)
    where
        F: FnMut(*mut GcHeader),
    {
        assert!(self.sweeping.is_none(), "finish the sweep before walking");
        self.sync_lab();
        // SAFETY: STW pause + valid pages.
        unsafe {
            for page in self.new_space.from_pages() {
                page.for_each_object(|h, _| visitor(h));
            }
            for page in self.old_space.pages() {
                page.for_each_object(|h, _| visitor(h));
            }
            for page in self.large_space.pages() {
                page.for_each_object(|h, _| visitor(h));
            }
            for page in self.young_large_space.pages() {
                page.for_each_object(|h, _| visitor(h));
            }
        }
    }

    /// Old-space pages currently owned.
    #[must_use]
    pub fn old_space_page_count(&self) -> usize {
        self.old_space.page_count()
    }

    /// Take ownership of a page already filled by
    /// [`crate::heap_image::GcHeap::restore_old_space`].
    ///
    /// Keep dedicated large regions out of the ordinary free-list sweeper.
    pub(crate) fn adopt_restored_old_page(&mut self, page: crate::page::Page) {
        match page.header().space {
            crate::page::SpaceKind::Old => self.old_space.adopt_page(page),
            crate::page::SpaceKind::Large => self.large_space.adopt_page(page),
            _ => unreachable!("only tenured pages enter an image"),
        }
        self.marks_white = false;
    }

    /// Page lists for every space, in census order: old, young
    /// from-space, large, young large. Lets [`crate::census`] attribute
    /// objects to a space without opening up the space fields.
    pub(crate) fn census_spaces(&self) -> [(crate::page::SpaceKind, &[crate::page::Page]); 4] {
        assert!(self.sweeping.is_none(), "finish the sweep before walking");
        self.sync_lab();
        [
            (crate::page::SpaceKind::Old, self.old_space.pages()),
            (crate::page::SpaceKind::NewFrom, self.new_space.from_pages()),
            (crate::page::SpaceKind::Large, self.large_space.pages()),
            (
                crate::page::SpaceKind::NewLarge,
                self.young_large_space.pages(),
            ),
        ]
    }

    /// Record terminal hooks for the closed old pages just adopted.
    ///
    /// # Safety
    /// The list must contain exactly the old-space bodies with finalizers or
    /// destructors, in page order, and no handles from any other space.
    pub(crate) unsafe fn index_restored_disposal(&mut self, bodies: Vec<RawGc>) {
        self.restored_disposal = Some(super::RestoredDisposal {
            pages: self.old_space.page_count(),
            bodies,
        });
    }

    /// Trace the slots of a single object — exposed for the
    /// snapshot writer.
    ///
    /// # Safety
    ///
    /// `header` is a valid live header registered in the trace
    /// table.
    pub(crate) unsafe fn trace_one(&self, header: *mut GcHeader, visitor: impl FnMut(RawGc)) {
        // SAFETY: per docstring.
        unsafe {
            self.trace_table.edges(header, visitor);
        }
    }

    /// Page-base lookup helper used by the snapshot.
    pub fn page_base_of(offset: u32) -> *mut u8 {
        page_base_from_offset(offset)
    }

    /// Page-header-size helper.
    pub fn page_header_size() -> usize {
        PAGE_HEADER_SIZE
    }
}
