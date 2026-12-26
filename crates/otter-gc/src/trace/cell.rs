//! Bind page cells to the owning heap's trace and reclamation hooks.
//!
//! # Contents
//! - Borrowed live bodies for stopped tracing and image relocation.
//! - One cleanup sequence for collection and terminal heap disposal.
//!
//! # Invariants
//! - A stopped walk grants exclusive payload access until the visit ends.
//! - Sweep workers claim dead headers, but only the owning mutator invokes
//!   hooks, before any filler or allocation can overwrite the original header.
//! - Terminal disposal drops the entire host table after disposing bodies.
//!
//! # See also
//! - [`super::TraceTable`] and [`crate::page::PageCell`].

use super::{BodyTracer, TraceTable};
use crate::compressed::RawGc;
use crate::header::{FREE_TAG, GcHeader};
use crate::host_refs::HostRefTable;
use crate::page::PageCell;

/// A registered payload borrowed exclusively during a stopped page walk.
pub(crate) struct TraceCell<'a> {
    cell: PageCell<'a>,
    trace: super::TraceFn,
}

impl<'a> TraceCell<'a> {
    pub(crate) fn header(&self) -> &'a GcHeader {
        self.cell.header
    }

    pub(crate) fn offset(&self) -> usize {
        self.cell.offset
    }

    #[inline]
    pub(crate) fn trace(&mut self, visitor: &mut BodyTracer<'_>) {
        // SAFETY: the registration and exclusive borrow were established together.
        unsafe { (self.trace)(self.cell.as_ptr(), visitor) }
    }

    #[inline]
    pub(crate) fn edges(&mut self, visit: impl FnMut(RawGc)) {
        super::observe_edges(|tracer| self.trace(tracer), visit);
    }
}

impl TraceTable {
    /// # Safety
    /// The page belongs to this table's heap and grants exclusive access to
    /// all live payloads until the iterator and every yielded cell are dropped.
    pub(crate) unsafe fn live_cells<'a>(
        &'a self,
        page: &'a crate::page::Page,
    ) -> impl Iterator<Item = TraceCell<'a>> + 'a {
        // SAFETY: the stopped walk owns the initialized page prefix.
        unsafe { page.cells() }.filter_map(move |cell| {
            let header = cell.header;
            if header.type_tag() == FREE_TAG || header.is_swept() || header.is_forwarded() {
                return None;
            }
            let trace = self.get(header.type_tag()).expect("registered live cell");
            Some(TraceCell { cell, trace })
        })
    }

    /// # Safety
    /// The unpublished image cell must match this heap's layout and be
    /// available exclusively, with every referenced page pinned.
    pub(crate) unsafe fn relocate_cell(
        &self,
        cell: &PageCell<'_>,
        relocation: &crate::Relocation,
    ) -> bool {
        let Some(trace) = self.image_trace(cell.header.type_tag()) else {
            return false;
        };
        // SAFETY: the image owner supplies matching payload and relocation map.
        unsafe { trace(cell.as_ptr(), relocation) };
        true
    }

    /// # Safety
    /// The caller owns the restored body exclusively after relocation.
    pub(crate) unsafe fn retrace_cell(&self, cell: PageCell<'_>) {
        // SAFETY: the image owner retained this registered cell through relocation.
        unsafe { self.trace(cell.as_ptr(), &mut super::body_tracer(&mut |_| {})) };
    }

    /// # Safety
    /// The offset names an intact, exclusively owned dead payload matching
    /// this table. A sweep queue entry must be consumed exactly once.
    pub(crate) unsafe fn reclaim(&self, raw: RawGc, hosts: &mut HostRefTable) {
        // SAFETY: the caller owns this dead cell until all hooks finish.
        unsafe { self.run_cleanup(raw.as_header_ptr(), Some(hosts)) }
    }

    /// # Safety
    /// The heap is shutting down. All workers have stopped and the page or
    /// restored disposal index still owns this initialized cell.
    pub(crate) unsafe fn dispose(&self, raw: RawGc) {
        let ptr = raw.as_header_ptr();
        // SAFETY: terminal heap ownership keeps this header initialized.
        let header = unsafe { &*ptr };
        let tag = header.type_tag();
        if tag != FREE_TAG
            && self.needs_disposal(tag)
            && !header.is_swept()
            && !header.is_forwarded()
        {
            // SAFETY: the heap retains the host table through terminal disposal.
            unsafe { self.run_cleanup(ptr, None) }
        }
    }

    /// # Safety
    /// Exclusive ownership of a registered, initialized, unforwarded payload.
    /// The swept bit may already be set by the worker that queued it.
    unsafe fn run_cleanup(&self, ptr: *mut GcHeader, hosts: Option<&mut HostRefTable>) {
        // SAFETY: all three hooks use the original registration. Claim before
        // invoking user code so unwinding cannot cause a second disposal.
        unsafe {
            let header = &*ptr;
            let tag = header.type_tag() as usize;
            if !header.is_swept() {
                header.set_swept();
            }
            if let (Some(hosts), Some(release)) = (hosts, self.host_release_table[tag]) {
                release(ptr, hosts);
            }
            if let Some(finalize) = self.finalize_table[tag] {
                finalize(ptr);
            }
            if let Some(drop_body) = self.drop_table[tag] {
                drop_body(ptr);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::ReleaseHostRefs;
    use crate::{GcHeap, SafeFinalize, SafeTraceable};

    #[test]
    fn dead_payloads_release_then_finalize_then_drop_once() {
        struct Body(u32, u8);
        impl SafeTraceable for Body {
            const TYPE_TAG: u8 = 1;
            fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
        }
        impl ReleaseHostRefs for Body {
            fn release_host_refs(&mut self, table: &mut HostRefTable) {
                assert_eq!(self.1, 0);
                table.release(self.0);
                self.1 = 1;
            }
        }
        impl SafeFinalize for Body {
            fn finalize_safe(&mut self) {
                assert_eq!(self.1, 1);
                self.1 = 2;
            }
        }
        static DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        impl Drop for Body {
            fn drop(&mut self) {
                assert_eq!(self.1, 2);
                DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let _guard = crate::compressed::CAGE_TEST_LOCK.lock().unwrap();
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        heap.register_host_release::<Body>();
        heap.register_finalize::<Body>();
        let index = heap.host_refs_mut().insert(Box::new(42));
        heap.alloc(Body(index, 0)).unwrap();
        heap.collect_minor_with_roots(&mut |_| {}).unwrap();
        assert!(heap.host_refs().is_empty());
        for extra in [0, crate::page::LARGE_OBJECT_THRESHOLD] {
            let index = heap.host_refs_mut().insert(Box::new(42));
            heap.alloc_old_trailing_with_roots(Body(index, 0), extra, &mut |_| {})
                .unwrap();
        }
        heap.collect_full(&mut |_| {}).unwrap();
        assert!(heap.host_refs().is_empty());
        heap.collect_full(&mut |_| {}).unwrap();
        drop(heap);
        assert_eq!(DROPS.load(std::sync::atomic::Ordering::Relaxed), 3);
    }
}
