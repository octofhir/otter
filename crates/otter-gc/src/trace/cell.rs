//! Bind page cells to the owning heap's trace and reclamation hooks.
//!
//! # Contents
//! - Pinned page metadata and exclusive nursery evacuation claims.
//! - Phase-bound marking claims for stopped trace dispatch.
//! - Borrowed header indices and exclusive registered cell visits.
//! - [projection] lends typed bodies, atomic fields and bounded inline spans.
//! - Mutable projections require a typed write grant or stopped registration.
//!   A suffix must acquire its own lock before either worker can project it.
//! - [TraceCell] owns the checked layout until its terminal dispatch.
//! - Borrowed live bodies for stopped tracing and image relocation.
//! - [Retired] owns destruction before any cleanup hook can unwind.
//!
//! # Invariants
//! - Pinned cells retain their page metadata. Bump and live-byte counters
//!   may change atomically, but the space and age mark stay fixed.
//! - Only the handles selected by a locked variant become writable slots.
//! - A stopped walk owns the fixed payload. Shared tails may also be
//!   borrowed by paused native code and never become exclusive slices.
//! - Image retracing retains the binding established by relocation until
//!   all copied edges are fixed and the derived addresses can be rebuilt.
//! - Sweep workers claim dead headers, but only the owning mutator invokes
//!   hooks, before any filler or allocation can overwrite the original header.
//! - Terminal disposal drops the entire host table after disposing bodies.
//!
//! # See also
//! - [`super::TraceTable`] and [`crate::page::PageCell`].

use super::{BodyTracer, TracePass, TraceTable};
use crate::compressed::RawGc;
use crate::header::{Evacuated, FREE_TAG, GcHeader, HEADER_SIZE};
use crate::page::{PageCell, SpaceKind};
mod projection;
use crate::page::HeaderPin;
pub(crate) use projection::{Owner, TraceBody};
pub use projection::{Resident, Restoring};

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

/// Exclusive access to an unpublished from-space body. The source header
/// remains shared because competing visitors still poll its atomic flags.
pub(crate) struct ClaimedCell<'a> {
    claim: crate::header::ForwardingClaim<'a>,
    source: MoveSource<'a>,
}

/// The source registration and physical extent are selected before the CAS.
/// Only the winner can consume the fixed owner and its inline suffix.
pub(super) struct MoveSource<'a> {
    pin: HeaderPin<'a>,
    aligned: usize,
    layout: &'static super::PayloadLayout,
}

impl<'a> ClaimedCell<'a> {
    pub(crate) fn size(&self) -> usize {
        self.source.aligned
    }

    pub(crate) fn site(&self) -> u16 {
        self.claim.site()
    }

    #[inline]
    pub(crate) fn move_to(
        self,
        target: crate::scavenger::evacuation::MoveTarget<'_>,
        marking: bool,
    ) -> Evacuated {
        let (storage, entry) = target.into_parts();
        let header = self.claim.destination_header(entry, marking);
        (self.source.layout.evacuate)(self.source, storage, header);
        self.claim.publish(entry);
        entry
    }
}

static_assertions::assert_not_impl_any!(ClaimedCell<'static>: Copy, Clone);

/// A scavenge can copy only a claimed nursery cell. Losing workers get
/// the published offset without ever borrowing the source payload.
pub(crate) enum EvacuationTarget<'a> {
    Old,
    Large(HeaderPin<'a>),
    Survivor,
    Forwarded(Evacuated),
    Claimed {
        cell: ClaimedCell<'a>,
        promote: bool,
    },
}

impl crate::marking::BlackClaim<'_> {
    /// Consume the sole stopped claim with its own registered layout.
    #[inline]
    pub(crate) fn trace(self, local: &mut Vec<Gray>) {
        let (table, body) = self.into_parts();
        let mut cell = table
            .checked_cell(body)
            .expect("registered marking payload");
        cell.trace(&mut BodyTracer::marking(local));
    }
}

/// A stopped walk binds the live payload to its registered dispatch once.
pub(crate) struct TraceCell<'a> {
    body: TraceBody<'a>,
    layout: &'static super::PayloadLayout,
}

impl<'a> TraceCell<'a> {
    pub(crate) fn weak_kind(&self) -> Option<super::WeakKind> {
        self.layout.weak_kind
    }

    /// Stopped tracing edits only the payload. Verification and evacuation
    /// retain this disjoint header for the lifetime of their page grant.
    pub(crate) fn header(&self) -> &'a GcHeader {
        self.body.pinned_header()
    }

    pub(crate) fn header_pin(&self) -> HeaderPin<'a> {
        self.body.header_pin()
    }

    pub(crate) fn raw(&self) -> RawGc {
        self.body.raw()
    }

    #[inline]
    fn run(&mut self, pass: TracePass<'_, '_>) {
        (self.layout.trace)(self, pass)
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

/// A consumed cell cannot be traced again through its former binding.
pub(super) struct Retired<'a>(TraceCell<'a>);

impl TraceCell<'_> {
    /// Select the borrowing mode before constructing any tail reference.
    /// A shared window never passes through an exclusive slice, even
    /// during image relocation or a remembered-only trace.
    #[inline(always)]
    pub(super) fn trace_fields<T: super::SafeTraceable>(
        &mut self,
        fixed: fn(&mut T, &mut BodyTracer<'_>),
        visitor: &mut BodyTracer<'_>,
        pass: super::WordPass,
    ) -> &mut T {
        match T::WORD_TRACE.map(|plan| plan.0) {
            None => {
                let body = self.project::<T>();
                fixed(body, visitor);
                body
            }
            Some(super::WordWalk::Handles(count)) => {
                let (body, words) = self.handle_words::<T>(|body| {
                    fixed(body, visitor);
                    count(body)
                });
                for word in words {
                    visitor.compressed_word(word);
                }
                body
            }
            Some(super::WordWalk::Exclusive(visit)) => {
                let (body, words) = self.dense_words::<T>();
                fixed(body, visitor);
                visit(body, words, visitor, pass);
                body
            }
            Some(super::WordWalk::Initialized(visit)) => {
                let (body, words) = self.initialized_words::<T>();
                fixed(body, visitor);
                for word in words {
                    visit(word, visitor);
                }
                body
            }
            Some(super::WordWalk::Shared(visit)) => {
                let words = self.body.shared_tail::<T>();
                let body = self.project::<T>();
                fixed(body, visitor);
                visit(body, words, visitor, pass);
                body
            }
        }
    }

    #[inline(always)]
    pub(super) fn visit_words<T: super::SafeTraceable>(
        &mut self,
        visitor: &mut BodyTracer<'_>,
        pass: super::WordPass,
    ) {
        let fixed = match pass {
            super::WordPass::Full => T::trace_slots_safe,
            super::WordPass::Remembered => T::trace_remembered_slots_safe,
        };
        // A remembered suffix and its owner may belong to distinct
        // workers. Acquire before even the fixed header becomes &mut T.
        if T::LAYOUT_LOCKED
            && matches!(
                T::WORD_TRACE,
                Some(super::WordTrace(super::WordWalk::Initialized(_)))
            )
            && matches!(visitor.target, super::TraceTarget::Evacuate(_))
        {
            self.body.pinned_header().with_layout_lock(|| {
                self.trace_fields::<T>(fixed, visitor, pass);
            });
        } else {
            self.trace_fields::<T>(fixed, visitor, pass);
        }
    }
}

impl<'h> crate::heap::walk::StoppedPage<'h> {
    /// Each live cell inherits the table and pause of its unique page grant.
    pub(crate) fn live_cells(self) -> impl Iterator<Item = TraceCell<'h>> + 'h {
        let (table, cells) = self.into_parts();
        cells.filter_map(move |cell| {
            let header = cell.header();
            if header.type_tag() == FREE_TAG || header.is_swept() || header.is_forwarded() {
                return None;
            }
            Some(
                table
                    .checked_cell(TraceBody::from_cell(&cell))
                    .expect("registered page payload with valid extent"),
            )
        })
    }
}

impl<'page> crate::heap_image::RestoreVisit<'_, 'page> {
    pub(crate) fn sever(self) -> bool {
        let (table, body) = self.into_parts();
        let Some(sever) = table
            .lifecycle(body.header().type_tag())
            .and_then(|row| row.sever)
        else {
            return false;
        };
        let Some(cell) = table.checked_cell(body) else {
            return false;
        };
        sever(cell);
        true
    }

    pub(crate) fn relocate(self, relocation: &crate::Relocation) -> Option<TraceCell<'page>> {
        let (table, body) = self.into_parts();
        let mut cell = table.checked_cell(body)?;
        cell.run(TracePass::Image(relocation));
        Some(cell)
    }
}

impl TraceTable {
    #[inline]
    fn checked_cell<'a>(&self, body: TraceBody<'a>) -> Option<TraceCell<'a>> {
        let header = body.header();
        let layout = self.layouts[header.type_tag() as usize]?;
        (header.size_bytes() as usize >= layout.minimum_bytes).then_some(TraceCell { body, layout })
    }
}

impl crate::heap::scavenger::ScanGrant<'_, '_> {
    /// A nursery scan can bind a payload only through its owning table.
    /// The mutable binding expires before another queue entry can run.
    #[inline(always)]
    pub(crate) fn with_cell<R>(self, visit: impl for<'pin> FnOnce(&mut TraceCell<'pin>) -> R) -> R {
        let (table, body) = self.into_parts();
        let mut cell = table
            .checked_cell(body)
            .expect("registered live payload with valid extent");
        visit(&mut cell)
    }
}

impl crate::heap::walk::Terminal<'_, '_> {
    /// The consumed grant binds the final hook dispatch to the same table
    /// that selected the body, even if teardown skips host releases.
    #[inline]
    pub(crate) fn finish(self) {
        let (table, body, hosts) = self.into_parts();
        let cell = table
            .checked_cell(body)
            .expect("registered terminal payload");
        // A terminal binding is private from creation through destruction.
        // No stopped visitor can have retained its header.
        let header = cell.body.header();
        let tag = header.type_tag();
        if !header.is_swept() {
            header.set_swept();
        }
        (cell.layout.retire)(Retired(cell), table.lifecycle(tag), hosts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_refs::HostSlots;
    use crate::trace::ReleaseHostRefs;
    use crate::{GcHeap, SafeFinalize, SafeTraceable};

    #[test]
    fn panicking_finalizer_still_releases_installed_storage() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::sync::Arc;
        struct Body(Arc<()>, bool);
        impl SafeTraceable for Body {
            const TYPE_TAG: u8 = 1;
            fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
        }
        impl SafeFinalize for Body {
            fn finalize_safe(&mut self) {
                assert!(Arc::strong_count(&self.0) >= 2);
                if self.1 {
                    panic!("finalizer failed");
                }
            }
        }
        let _guard = crate::compressed::CAGE_TEST_LOCK.lock().unwrap();
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        heap.register_finalize::<Body>();
        let held = Arc::new(());
        heap.alloc_old(Body(held.clone(), true)).unwrap();
        heap.alloc_old(Body(held.clone(), false)).unwrap();
        let err = catch_unwind(AssertUnwindSafe(|| heap.collect_full(&mut |_| {}))).unwrap_err();
        assert_eq!(err.downcast_ref::<&str>(), Some(&"finalizer failed"));
        assert_eq!(Arc::strong_count(&held), 1);
        drop(heap);
        assert_eq!(Arc::strong_count(&held), 1);
    }

    #[test]
    fn dead_payloads_release_then_finalize_then_drop_once() {
        struct Body(u32, u8);
        impl SafeTraceable for Body {
            const TYPE_TAG: u8 = 1;
            fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
        }
        impl ReleaseHostRefs for Body {
            fn release_host_refs(&mut self, table: HostSlots<'_>) {
                assert_eq!(self.1, 0);
                table.release::<i32>(self.0);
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
        let index = heap.intern_host_ref::<Body>(42);
        heap.alloc(Body(index, 0)).unwrap();
        heap.collect_minor_with_roots(&mut |_| {}).unwrap();
        assert!(heap.host_refs().is_empty());
        for extra in [0, crate::page::LARGE_OBJECT_THRESHOLD] {
            let index = heap.intern_host_ref::<Body>(42);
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
