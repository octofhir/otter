//! Heap page census, snapshot walks and restored-page adoption.
//!
//! # Contents
//! - Check current buffer and ordinary pages before consulting large regions.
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
use crate::compressed::RawGc;
use crate::page::{CELL_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE};
use crate::trace::SafeTraceable;

impl GcHeap {
    /// Published capacity and survivor boundary of a resident nursery page.
    /// The active LAB must be published before inspecting its remaining room.
    #[doc(hidden)]
    pub fn nursery_page_state(&self, offset: u32) -> Option<(usize, usize)> {
        let page = self.new_space.region_page(offset)?;
        Some((page.bump_remaining(), page.header().age_mark()))
    }

    /// Check page ownership before touching the candidate header. Nursery
    /// pages are bounded and only the active semispace is addressable.
    /// This cannot identify reuse of an offset in the same live region.
    #[inline]
    pub(super) fn owns_region(&self, raw: RawGc) -> bool {
        let offset = raw.offset();
        let within = offset as usize % PAGE_SIZE;
        if !offset.is_multiple_of(CELL_SIZE as u32) || within < PAGE_HEADER_SIZE {
            return false;
        }
        // The aligned cage makes the low word of the LAB address its offset.
        // The top can reach the exclusive 4 GiB end, so compare it at full width.
        if self.lab_start != 0 && (self.lab_start as u32 ^ offset) < PAGE_SIZE as u32 {
            let base = self.lab_start & !(PAGE_SIZE - 1);
            return base + within < self.lab.top;
        }
        if self.old_space.owns_region_start(offset) {
            return true;
        }
        // Recycled pages may retain old headers beyond the new frontier.
        if let Some(page) = self.new_space.region_page(offset) {
            return within < page.header().bump_cursor();
        }
        self.large_space.owns_region_start(offset)
            || self.young_large_space.owns_region_start(offset)
    }

    /// Whether an offset belongs to an active nursery or young large-object
    /// region. This does not dereference or prove liveness of the candidate.
    /// A rooted cell can be classified this way before evacuation starts.
    #[must_use]
    pub fn in_young_region(&self, raw: RawGc) -> bool {
        if raw.is_null() {
            return false;
        }
        let offset = raw.offset();
        if self.young_large_space.owns_region_start(offset) {
            return true;
        }
        self.new_space.region_page(offset).is_some()
    }

    /// Type tag for a current object on an active page of this heap.
    #[doc(hidden)]
    #[must_use]
    pub fn raw_type_tag(&self, raw: RawGc) -> Option<u8> {
        if !self.owns_region(raw) {
            return None;
        }
        raw.erase()
            .with_header(|header| header.payload_is_current().then(|| header.type_tag()))
            .flatten()
    }

    /// The typed slot supplies T. Check ownership and registration here;
    /// payload access checks the header once, immediately before borrowing.
    #[inline]
    pub(crate) fn check_local_target<T: SafeTraceable>(&self, raw: RawGc) {
        assert!(
            self.owns_region(raw) && self.trace_table.registered_as::<T>(),
            "invalid local target"
        );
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
        match page.header().space() {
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

    /// Only the destination relocation walk can supply the index.
    pub(crate) fn index_restored_disposal(&mut self, hooks: crate::heap_image::RestoredHooks) {
        self.restored_disposal = Some(super::RestoredDisposal {
            pages: self.old_space.page_count(),
            bodies: hooks.into_bodies(),
        });
    }

    /// Snapshot tracing borrows each body exclusively, including bodies
    /// normally inspected by compiler threads and concurrent markers.
    pub(crate) fn with_snapshot_pause<R>(&mut self, visit: impl FnOnce(&mut Self) -> R) -> R {
        struct Pause<'h> {
            heap: &'h mut GcHeap,
            resume: bool,
        }
        impl Drop for Pause<'_> {
            fn drop(&mut self) {
                if self.resume {
                    self.heap.resume_concurrent_marking();
                }
            }
        }

        let right = self.read_right();
        let _exclusive = right.exclude();
        self.finish_sweeping();
        let resume = self.marking.is_concurrent();
        self.marking.stop_concurrent(&mut self.gc_threads);
        let pause = Pause { heap: self, resume };
        visit(pause.heap)
    }
}

#[test]
fn failed_snapshot_releases_readers_and_resumes_pending_marking() {
    let _guard = crate::compressed::CAGE_TEST_LOCK.lock().unwrap();
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = crate::HandleScope::new(heap.handle_stack());
    let root = scope
        .alloc_old(&mut heap, crate::test_support::OpaqueLeaf { payload: 7 })
        .unwrap();
    heap.start_concurrent_marking_work(&mut |_| {}).unwrap();
    let concurrent = heap.marking.is_concurrent();
    // A zero-length sink refuses the buffered document during the pause.
    let mut sink: &mut [u8] = &mut [];
    let error = crate::devtools_snapshot::write_heap_snapshot(&mut heap, &mut sink).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
    assert_eq!(heap.marking.is_concurrent(), concurrent);
    assert!(!heap.read_right().read().yield_requested());
    heap.collect_full(&mut |_| {}).unwrap();
    assert_eq!(root.read(&heap, |leaf| leaf.payload), 7);
}

#[test]
fn recycled_nursery_page_does_not_revive_unallocated_offsets() {
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let first = heap
        .alloc(crate::test_support::OpaqueLeaf { payload: 1 })
        .unwrap();
    let second = heap
        .alloc(crate::test_support::OpaqueLeaf { payload: 2 })
        .unwrap();
    assert!(heap.raw_type_tag(second.raw()).is_some());
    heap.collect_minor(crate::EmptyRoots).unwrap();
    heap.alloc(crate::test_support::OpaqueLeaf { payload: 3 })
        .unwrap();
    heap.collect_minor(crate::EmptyRoots).unwrap();
    let replacement = heap
        .alloc(crate::test_support::OpaqueLeaf { payload: 4 })
        .unwrap();
    assert_eq!(first.offset(), replacement.offset());
    assert!(heap.raw_type_tag(replacement.raw()).is_some());
    assert!(heap.in_young_region(second.raw()));
    assert_eq!(heap.raw_type_tag(second.raw()), None);
}
