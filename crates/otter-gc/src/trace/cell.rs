//! Bind page cells to the owning heap's trace and reclamation hooks.
//!
//! # Contents
//! - Pinned page metadata and exclusive nursery evacuation claims.
//! - Borrowed live bodies for stopped tracing and image relocation.
//! - One cleanup sequence for collection and terminal heap disposal.
//!
//! # Invariants
//! - Pinned cells retain their page metadata. Bump and live-byte counters
//!   may change atomically, but the space and age mark stay fixed.
//! - A stopped walk grants exclusive payload access until the visit ends.
//! - Sweep workers claim dead headers, but only the owning mutator invokes
//!   hooks, before any filler or allocation can overwrite the original header.
//! - Terminal disposal drops the entire host table after disposing bodies.
//!
//! # See also
//! - [`super::TraceTable`] and [`crate::page::PageCell`].

use super::{BodyTracer, TracePass, TraceTable};
use crate::compressed::RawGc;
use crate::header::{ClaimedCell, Evacuated, FREE_TAG, ForwardingClaim, GcHeader};
use crate::host_refs::HostRefTable;
use crate::page::{Page, PageCell, PageHeader, SpaceKind};

/// One pending old-generation visit. Queue entries cannot be copied or
/// constructed from arbitrary root offsets. A drain still needs its heap
/// pause or concurrent job to pin the cell and supply the matching layout.
#[repr(transparent)]
pub(crate) struct Gray(std::num::NonZeroU32);

impl Gray {
    #[inline]
    fn new(raw: RawGc) -> Self {
        Self(std::num::NonZeroU32::new(raw.offset()).expect("null marking entry"))
    }

    #[inline]
    pub(crate) fn raw(&self) -> RawGc {
        RawGc(self.0.get())
    }

    /// Called by the evacuation winner after installing the gray header.
    #[inline]
    pub(crate) fn promoted(entry: crate::header::Evacuated) -> Self {
        assert!(entry.promoted());
        Self::new(RawGc(entry.offset()))
    }

    /// Only the first store after a black visit needs a new queue entry.
    #[inline]
    pub(crate) fn changed(body: &TraceBody<'_>) -> Option<Self> {
        let header = body.header();
        (!header.is_young() && header.try_regray()).then(|| Self::new(body.raw()))
    }
}

/// A scavenge can copy only a claimed nursery cell. Losing workers get
/// the published offset without ever borrowing the source payload.
pub(crate) enum EvacuationTarget<'a> {
    Old,
    Large(&'a GcHeader),
    Survivor,
    Forwarded(Evacuated),
    Claimed {
        cell: ClaimedCell<'a>,
        promote: bool,
    },
}

/// A worker's view of the immutable cage base. Load it once per drain.
/// This carries no permission to dereference an arbitrary offset.
#[derive(Clone, Copy)]
pub(crate) struct TraceCage(*mut u8);

impl TraceCage {
    #[inline]
    pub(crate) fn current() -> Self {
        Self(crate::compressed::cage_base())
    }

    #[cfg(test)]
    pub(crate) fn test_buffer(base: *mut u8) -> Self {
        Self(base)
    }

    /// Construct an address without granting access to the allocation.
    #[inline]
    pub(crate) fn address(self, offset: u32) -> *mut u8 {
        self.0.wrapping_add(offset as usize)
    }

    /// # Safety
    /// The stopped nursery owns this non-null cell for the whole visit.
    /// All workers access from-space bodies via the forwarding protocol.
    #[inline(always)]
    pub(crate) unsafe fn evacuation_target(
        self,
        raw: &RawGc,
        force_promotion: bool,
        verify: impl FnOnce(&GcHeader),
    ) -> EvacuationTarget<'_> {
        // SAFETY: the scavenge pins the source and all published copies.
        let body = unsafe { self.resolve(raw) };
        verify(body.header());
        let page = body.page();
        match page.space {
            SpaceKind::Old | SpaceKind::Large => EvacuationTarget::Old,
            SpaceKind::NewLarge => EvacuationTarget::Large(body.header()),
            SpaceKind::NewTo => EvacuationTarget::Survivor,
            SpaceKind::NewFrom => {
                let ptr = body.ptr.as_ptr();
                // SAFETY: only from-space cells participate. The page and
                // age mark stay fixed while workers compete for the payload.
                match unsafe { GcHeader::claim_forwarding(ptr) } {
                    ForwardingClaim::Forwarded(copy) => EvacuationTarget::Forwarded(copy),
                    ForwardingClaim::Claimed(cell) => EvacuationTarget::Claimed {
                        cell,
                        promote: force_promotion || page.survived(*raw),
                    },
                }
            }
        }
    }

    /// # Safety
    /// The offset names an initialized header pinned throughout the visit.
    #[inline]
    pub(crate) unsafe fn resolve(self, raw: &RawGc) -> TraceBody<'_> {
        assert!(!raw.is_null(), "null trace target");
        TraceBody {
            ptr: std::ptr::NonNull::new(self.address(raw.offset()).cast()).expect("live header"),
            pin: std::marker::PhantomData,
        }
    }

    /// # Safety
    /// Non-null edges are on pinned pages. A concurrent nursery target
    /// can still be under construction, so inspect its page first.
    #[inline]
    pub(crate) unsafe fn shade(self, raw: RawGc, concurrent: bool) -> Option<Gray> {
        if raw.is_null() {
            return None;
        }
        if concurrent {
            let ptr = self.address(raw.offset());
            // SAFETY: the cycle pins this page, including its space tag.
            if matches!(
                unsafe { Page::space_of(ptr) },
                SpaceKind::NewFrom | SpaceKind::NewTo | SpaceKind::NewLarge
            ) {
                return None;
            }
        }
        // SAFETY: stopped edges and published old edges have initialized headers.
        unsafe { self.resolve(&raw) }
            .header()
            .try_shade_old()
            .then(|| Gray::new(raw))
    }
}

/// An initialized header pinned by a page borrow or a collector phase.
/// Retain the original mapping provenance for payload writes. A shared
/// header reference alone cannot authorize access to the adjacent bytes.
pub(crate) struct TraceBody<'a> {
    ptr: std::ptr::NonNull<GcHeader>,
    pin: std::marker::PhantomData<&'a GcHeader>,
}

impl<'a> TraceBody<'a> {
    #[inline]
    fn page(&self) -> &PageHeader {
        let base = Page::page_base_of(self.ptr.as_ptr().cast());
        // SAFETY: the original mapping covers the owning page header.
        // The collector pins its layout and shares only atomic updates.
        unsafe { &*base.cast::<PageHeader>() }
    }

    #[inline]
    pub(crate) fn raw(&self) -> RawGc {
        RawGc::of_header(self.header())
    }

    /// A forwarding word is readable only after the evacuation winner
    /// publishes it. Absence implies death only after all workers join.
    #[inline]
    pub(crate) fn forwarded(&self) -> Option<crate::header::Evacuated> {
        self.header().is_forwarded().then(|| {
            // SAFETY: the acquire above observed the completed copy. The
            // pinned mapping covers the cell including its forwarding word.
            unsafe { GcHeader::read_forwarding(self.ptr.as_ptr()) }
        })
    }

    #[inline]
    pub(crate) fn space(&self) -> crate::page::SpaceKind {
        self.page().space
    }

    fn from_cell(cell: &PageCell<'a>) -> Self {
        Self {
            ptr: std::ptr::NonNull::new(cell.as_ptr()).expect("page cell"),
            pin: std::marker::PhantomData,
        }
    }

    #[inline]
    pub(crate) fn header(&self) -> &'a GcHeader {
        // SAFETY: resolution pins the initialized header for this lifetime.
        unsafe { self.ptr.as_ref() }
    }

    #[inline]
    pub(crate) fn account_live(&self) -> usize {
        self.page().account_live(self.header())
    }

    #[inline]
    pub(super) fn snapshot_ptr<T: super::SafeTraceable>(&self) -> *const T {
        debug_assert_eq!(self.header().type_tag(), T::TYPE_TAG);
        self.ptr.as_ptr().wrapping_add(1).cast()
    }

    #[inline]
    pub(crate) fn payload<T: super::SafeTraceable>(&mut self) -> *mut T {
        debug_assert_eq!(self.header().type_tag(), T::TYPE_TAG);
        self.ptr.as_ptr().wrapping_add(1).cast()
    }
}

/// A stopped walk binds the live payload to its registered dispatch once.
pub(crate) struct TraceCell<'a> {
    body: TraceBody<'a>,
    trace: super::TraceFn,
}

impl<'a> TraceCell<'a> {
    pub(crate) fn header(&self) -> &'a GcHeader {
        self.body.header()
    }

    pub(crate) fn raw(&self) -> RawGc {
        self.body.raw()
    }

    #[inline]
    fn run(&mut self, pass: TracePass<'_, '_>) {
        // SAFETY: only a stopped walk can bind the registered handler
        // to this exclusive body. The visitor cannot retain either borrow.
        unsafe { (self.trace)(&mut self.body, pass) }
    }

    #[inline]
    pub(crate) fn trace(&mut self, visitor: &mut BodyTracer<'_>) {
        self.run(TracePass::Full(visitor));
    }

    #[inline]
    pub(crate) fn trace_remembered(&mut self, visitor: &mut BodyTracer<'_>) {
        self.run(TracePass::Remembered(visitor));
    }

    #[inline]
    pub(crate) fn ephemerons(&mut self, visitor: &mut super::EphemeronVisitor<'_>) {
        self.run(TracePass::Ephemerons(visitor));
    }

    #[inline]
    pub(crate) fn edges(&mut self, visit: impl FnMut(RawGc)) {
        super::observe_edges(|tracer| self.trace(tracer), visit);
    }
}

impl TraceTable {
    /// # Safety
    /// The body belongs to this table and its initialized payload is
    /// exclusively available for the entire returned borrow.
    #[inline]
    pub(crate) unsafe fn bind<'a>(&self, body: TraceBody<'a>) -> TraceCell<'a> {
        let trace = self
            .get(body.header().type_tag())
            .expect("registered live cell");
        TraceCell { body, trace }
    }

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
            // SAFETY: the page walk yields each exclusive live payload once.
            Some(unsafe { self.bind(TraceBody::from_cell(&cell)) })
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
        let Some(trace) = self.get(cell.header.type_tag()) else {
            return false;
        };
        let mut cell = TraceCell {
            body: TraceBody::from_cell(cell),
            trace,
        };
        cell.run(TracePass::Image(relocation));
        true
    }

    /// # Safety
    /// The caller owns the restored body exclusively after relocation.
    pub(crate) unsafe fn retrace_cell(&self, cell: PageCell<'_>) {
        // SAFETY: the image owner retained this registered cell through relocation.
        unsafe { self.bind(TraceBody::from_cell(&cell)) }
            .trace(&mut super::body_tracer(&mut |_| {}));
    }

    /// # Safety
    /// The offset names an intact, exclusively owned dead payload matching
    /// this table. A sweep queue entry must be consumed exactly once.
    pub(crate) unsafe fn reclaim(&self, raw: RawGc, hosts: &mut HostRefTable) {
        // SAFETY: the caller owns this dead cell until all hooks finish.
        unsafe { self.run_cleanup(TraceCage::current().resolve(&raw), Some(hosts)) }
    }

    /// # Safety
    /// The heap is shutting down. All workers have stopped and the page or
    /// restored disposal index still owns this initialized cell.
    pub(crate) unsafe fn dispose(&self, raw: RawGc) {
        // SAFETY: the terminal walk retains the initialized page.
        let body = unsafe { TraceCage::current().resolve(&raw) };
        let header = body.header();
        let tag = header.type_tag();
        if tag != FREE_TAG
            && self.needs_disposal(tag)
            && !header.is_swept()
            && !header.is_forwarded()
        {
            // SAFETY: the heap retains the host table through terminal disposal.
            unsafe { self.run_cleanup(body, None) }
        }
    }

    /// # Safety
    /// Exclusive ownership of a registered, initialized, unforwarded payload.
    /// The swept bit may already be set by the worker that queued it.
    unsafe fn run_cleanup(&self, mut body: TraceBody<'_>, hosts: Option<&mut HostRefTable>) {
        // SAFETY: all three hooks use the original registration. Claim before
        // invoking user code so unwinding cannot cause a second disposal.
        unsafe {
            let header = body.header();
            let tag = header.type_tag() as usize;
            if !header.is_swept() {
                header.set_swept();
            }
            if let (Some(hosts), Some(release)) = (hosts, self.host_release_table[tag]) {
                release(&mut body, hosts);
            }
            if let Some(finalize) = self.finalize_table[tag] {
                finalize(&mut body);
            }
            if let Some(drop_body) = self.drop_table[tag] {
                drop_body(&mut body);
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
