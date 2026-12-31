//! Minor collection, rooted evacuation and young large-body lifecycle.
//!
//! # Contents
//! - Combined roots, weak resolution and scavenge coordination.
//! - Nursery growth, promotion accounting and young-large admission.
//! - Full-trace regressions for ordinary promotion and to-space exhaustion.
//! - Repeated movement, finalization and observation expiry on recycled pages.
//!
//! # Invariants
//! - Helpers and compiler readers stop before nursery movement.
//! - All root sources, weak hooks and remembered parents keep their order.
//! - Evacuation revokes even observations issued by root preparation.
//!
//! # See also
//! - [`crate::scavenger`].
//! - [`super::walk`] reclaims unpromoted large cells.

#![forbid(unsafe_code)]

use super::{EmptyRoots, GcHeap, PendingRoots};
use crate::observation::{GcPauseKind, GcPauseTrigger};
use crate::oom::OutOfMemory;
use std::time::Instant;

/// Exclusive nursery access after joining helpers and retiring all LABs.
/// Only the pause owner below can issue this single-use borrow.
pub(super) struct MinorPause<'h>(&'h mut GcHeap);

impl<'h> MinorPause<'h> {
    pub(super) fn into_heap(self) -> &'h mut GcHeap {
        self.0
    }
}

impl GcHeap {
    /// Run a minor GC (Cheney scavenge).
    pub fn collect_minor(&mut self, _roots: EmptyRoots) -> Result<(), OutOfMemory> {
        self.collect_minor_internal(&mut |_| {})
    }

    /// A young large-object page for `aligned` bytes, when the nursery
    /// admits it. The copy-space bump extent and all young large cells share
    /// capacity. A scavenge may free room; a body that still cannot fit goes
    /// into the old large object space.
    pub(super) fn admit_young_large(
        &mut self,
        aligned: usize,
        allocation_roots: &mut PendingRoots<'_>,
    ) -> Result<Option<u32>, OutOfMemory> {
        let capacity = self.new_space.capacity_bytes();
        if self.always_allocate_depth != 0 || aligned > capacity {
            return Ok(None);
        }
        debug_assert_eq!(self.lab_start, 0);
        if self.young_large_space.allocated_bytes() + aligned > self.new_space.available_for_large()
        {
            self.collect_minor_observed(allocation_roots, GcPauseTrigger::NurseryCapacity)?;
            if aligned > self.new_space.available_for_large() {
                return Ok(None);
            }
        }
        Ok(Some(self.young_large_space.alloc(aligned)?))
    }

    /// Run a minor GC with caller-supplied root visitor.
    pub fn collect_minor_with_roots(
        &mut self,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(), OutOfMemory> {
        self.collect_minor_internal(external_visit)
    }

    pub(super) fn collect_minor_internal(
        &mut self,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(), OutOfMemory> {
        self.collect_minor_observed(external_visit, GcPauseTrigger::Explicit)
    }

    pub(super) fn collect_minor_observed(
        &mut self,
        external_visit: &mut PendingRoots<'_>,
        trigger: GcPauseTrigger,
    ) -> Result<(), OutOfMemory> {
        self.with_gc_pause_result(GcPauseKind::Minor, trigger, |heap| {
            heap.collect_minor_work(external_visit, trigger)
        })
    }

    fn collect_minor_work(
        &mut self,
        external_visit: &mut PendingRoots<'_>,
        trigger: GcPauseTrigger,
    ) -> Result<(), OutOfMemory> {
        // The scavenge needs the helpers and promotes into old space.
        self.complete_old_sweep();
        // A concurrent marker never reads young cells, but the scavenge needs
        // the helpers; it resumes once the nursery is evacuated.
        let resume_marking = self.marking.is_concurrent();
        self.marking.stop_concurrent(&mut self.gc_threads);
        self.retire_machine_labs();
        self.prepare_collection_observations();
        if crate::scavenger::gc_verify_enabled() {
            self.verify_remembered_complete();
        }
        // Preparation can observe the still-live nursery through &GcHeap.
        // Revoke those observations too, before the first forwarding write.
        self.observation_epoch.set(None);
        let scavenge_start = Instant::now();
        let nursery_at_maximum = self.new_space.at_maximum();
        let mut stats = match super::scavenger::scavenge(MinorPause(self), external_visit) {
            Ok(stats) => stats,
            Err(error) => {
                if resume_marking {
                    self.resume_concurrent_marking();
                }
                return Err(error);
            }
        };
        let released_large = self.finish_young_large();
        stats.reclaimed_bytes += released_large;
        if trigger == GcPauseTrigger::NurseryCapacity {
            self.new_space.note_survival_at_limit(&stats);
        }
        self.allocation_sites.digest(nursery_at_maximum);
        stats.minor_pause_ns = scavenge_start.elapsed().as_nanos() as u64;
        self.weak_cleanup_due |= !self.ephemerons.finalization_registries().is_empty();
        if self.max_heap_bytes != 0 {
            // Successful evacuation preserves copied/promoted bytes; only
            // doomed physical nursery cells disappear. Failed preflight never
            // reaches this commit. Payload token drops are drained separately.
            self.tracked_bytes = self
                .tracked_bytes
                .saturating_sub(stats.reclaimed_bytes as u64);
            self.drain_shared_external_releases();
        }
        self.stats.last_scavenge = stats;
        self.gc_stats.record_minor(&stats);
        self.seed_initial_old_generation_limit(&stats);
        // Per-tag counters drift between scavenges (young
        // allocations counted at alloc-time but never
        // decremented when the scavenger reclaims them); the
        // drift is corrected on the next full GC via
        // [`Self::reconcile_live_counts`]. Scavenge keeps the
        // hot path tight by not walking the live set just for
        // stats — see `bench_scavenge_4mb` for the cost of
        // adding a walk here.
        if resume_marking {
            self.resume_concurrent_marking();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HandleScope;
    use crate::page::{CELL_SIZE, PAGE_SIZE};
    use crate::space::NewSpace;
    use crate::test_support::OpaqueLeaf;

    #[test]
    fn nursery_flip_reuses_source_tail_after_cleanup_and_rejects_stale_observations() {
        use crate::page::LARGE_OBJECT_THRESHOLD;
        use std::sync::Arc;

        struct Probe(Arc<()>);
        impl crate::SafeTraceable for Probe {
            const TYPE_TAG: u8 = 0xd2;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }

        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let token = Arc::new(());
        let allocate = |heap: &mut GcHeap| {
            let extra = LARGE_OBJECT_THRESHOLD - GcHeap::cell_bytes::<Probe>(0);
            heap.alloc_trailing_with_roots(Probe(token.clone()), extra, &mut |_| {})
                .unwrap()
        };
        // Two cells per page. Only the first cell of the second page survives.
        allocate(&mut heap);
        allocate(&mut heap);
        let first = scope.local(allocate(&mut heap));
        let before = first.load(&heap);
        let stale = first.observe(&heap);
        let head = heap.new_space.from_pages()[0].cage_offset();
        let cold = heap.new_space.to_pages()[0].cage_offset();
        heap.collect_minor(EmptyRoots).unwrap();
        assert_eq!(Arc::strong_count(&token), 2);
        assert_eq!(heap.raw_type_tag(before.raw()), None);
        assert!(first.borrow(&heap).is_young());
        assert_ne!(first.load(&heap), before);

        // The next mutator bump can reuse the exact offset of the old
        // forwarding header. Even a matching type cannot revive its pin.
        allocate(&mut heap);
        let second = scope.local(allocate(&mut heap));
        assert_eq!(second.load(&heap), before);
        assert!(stale.borrow(&heap).is_none());
        assert!(stale.root(&heap, &scope).is_none());
        heap.collect_minor(EmptyRoots).unwrap();
        assert_eq!(Arc::strong_count(&token), 3);
        assert!(!first.borrow(&heap).is_young());
        assert!(second.borrow(&heap).is_young());
        assert_eq!(heap.new_space.from_pages()[0].cage_offset(), head);
        assert_eq!(heap.new_space.to_pages()[0].cage_offset(), cold);
        for root in [&first, &second] {
            root.read(&heap, |body| assert!(Arc::ptr_eq(&body.0, &token)));
        }
        heap.collect_minor(EmptyRoots).unwrap();
        assert!(!second.borrow(&heap).is_young());
        assert_eq!(heap.new_space.allocated_bytes(), 0);
        assert_eq!(Arc::strong_count(&token), 3);
        drop(scope);
        drop(heap);
        assert_eq!(Arc::strong_count(&token), 1);
    }

    #[test]
    fn preparation_cannot_keep_a_pin_to_the_pre_evacuation_address() {
        #[derive(Default)]
        struct Source {
            root: crate::Gc<OpaqueLeaf>,
            saved: std::cell::Cell<Option<crate::Observed<OpaqueLeaf>>>,
        }
        impl crate::RootStorage for Source {
            fn prepare_collection(&self, heap: &GcHeap) {
                let scope = HandleScope::new(heap.handle_stack());
                self.saved.set(Some(scope.local(self.root).observe(heap)));
            }
            fn mark(&self, visit: &mut dyn FnMut(crate::GcEdge)) {
                self.root.mark(visit);
            }
            fn relocate(&mut self, pass: &mut crate::RootRelocator<'_>) {
                self.root.relocate(pass);
            }
        }
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let original = heap.alloc(OpaqueLeaf { payload: 17 }).unwrap();
        heap.isolate_roots_mut::<Source>().root = original;
        heap.collect_minor(EmptyRoots).unwrap();
        let source = heap.isolate_roots::<Source>().unwrap();
        assert_ne!(original.offset(), source.root.offset());
        let scope = HandleScope::new(heap.handle_stack());
        let root = scope.local(source.root);
        let saved = source.saved.take().expect("preparation observed the root");
        assert!(saved.borrow(&heap).is_none());
        assert!(saved.borrow_mut(&mut heap).is_none());
        assert!(saved.root(&heap, &scope).is_none());
        assert_eq!(root.read(&heap, |leaf| leaf.payload), 17);
    }

    #[test]
    fn a_large_young_body_shares_the_lab_budget_and_promotes_in_place() {
        let mut heap = GcHeap::new().expect("heap");
        heap.set_gc_stress(0, false);
        heap.new_space = NewSpace::new(2).unwrap();
        let scope = HandleScope::new(heap.handle_stack());
        let mut roots = |_: &mut crate::BodyTracer<'_>| {};
        let small_tail = PAGE_SIZE / 4;
        let first = scope.local(
            heap.alloc_trailing_with_roots(OpaqueLeaf { payload: 17 }, small_tail, &mut roots)
                .unwrap(),
        );
        for _ in 0..2 {
            heap.alloc_trailing_with_roots(OpaqueLeaf { payload: 0 }, small_tail, &mut roots)
                .unwrap();
        }
        let before = heap.gc_stats.minor_gc_cycles;
        let large_tail = 3 * PAGE_SIZE / 2;
        let large_bytes = GcHeap::cell_bytes::<OpaqueLeaf>(large_tail);
        let large = scope.local(
            heap.alloc_trailing_with_roots(OpaqueLeaf { payload: 79 }, large_tail, &mut roots)
                .unwrap(),
        );
        assert_eq!(heap.gc_stats.minor_gc_cycles, before + 1);
        assert_eq!(heap.young_large_space.allocated_bytes(), large_bytes);
        assert!(
            heap.ensure_machine_allocation_with_roots(CELL_SIZE, &mut roots)
                .unwrap()
        );
        assert_eq!(
            heap.lab.remaining(),
            heap.new_space.available_for_large() - large_bytes
        );
        assert_eq!(first.read(&heap, |v| v.payload), 17);

        let offset = large.load(&heap);
        heap.collect_minor_with_roots(&mut roots).unwrap();
        assert_eq!(large.load(&heap), offset);
        assert_eq!(large.read(&heap, |v| v.payload), 79);
        assert_eq!(heap.young_large_space.allocated_bytes(), 0);
        assert_eq!(heap.large_space.allocated_bytes(), large_bytes);
    }

    struct SelfRelativeSlot {
        cached_slot: usize,
        child: crate::Gc<OpaqueLeaf>,
    }

    impl crate::SafeTraceable for SelfRelativeSlot {
        const TYPE_TAG: u8 = 0xD1;

        fn trace_slots_safe(&mut self, visitor: &mut crate::BodyTracer<'_>) {
            self.cached_slot = std::ptr::from_ref(&self.child).addr();
            visitor.handle(&mut self.child);
        }

        fn trace_remembered_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {
            panic!("newly copied or promoted bodies require the full trace callback");
        }
    }

    #[test]
    fn promoted_body_uses_full_trace_to_keep_its_only_child() {
        let mut heap = GcHeap::new().expect("heap");
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let child = heap.alloc(OpaqueLeaf { payload: 79 }).expect("child");
        let parent = scope
            .alloc(
                &mut heap,
                SelfRelativeSlot {
                    cached_slot: 0,
                    child,
                },
            )
            .expect("parent");
        heap.collect_minor(EmptyRoots).expect("copy");
        heap.collect_minor(EmptyRoots).expect("promote");
        let parent = parent.borrow(&heap);
        let child = heap.borrow_current(parent.read(|body| body.child));
        assert_eq!(child.read(|body| body.payload), 79);
        assert!(!parent.is_young());
        assert!(!child.is_young());
    }

    #[test]
    fn old_space_fallback_promotes_and_traces_moved_body() {
        let mut heap = GcHeap::new().expect("heap");
        heap.set_gc_stress(0, false);
        heap.new_space = NewSpace::new(1).unwrap();
        let scope = HandleScope::new(heap.handle_stack());
        let root = scope
            .alloc(
                &mut heap,
                SelfRelativeSlot {
                    cached_slot: 0,
                    child: crate::Gc::null(),
                },
            )
            .unwrap();
        let original = root.read(&heap, |body| std::ptr::from_ref(&body.child).addr());
        assert!(root.borrow(&heap).is_young());

        // A real filler keeps the retired page walkable after the flip.
        heap.new_space.to_pages_mut()[0]
            .retire_tail()
            .expect("empty to-space");
        heap.collect_minor(EmptyRoots).expect("promotion preflight");

        let stats = heap.stats().last_scavenge;
        assert_eq!(
            stats.promoted_bytes,
            GcHeap::cell_bytes::<SelfRelativeSlot>(0)
        );
        assert_eq!(stats.copied_bytes, 0);
        let moved = root.borrow(&heap);
        assert!(!moved.is_young());
        let offset = root.load(&heap).offset();
        assert!(
            heap.old_space
                .pages()
                .iter()
                .any(|page| { offset.wrapping_sub(page.cage_offset()) < PAGE_SIZE as u32 })
        );
        moved.read(|body| {
            assert_ne!(body.cached_slot, original);
            assert_eq!(
                body.cached_slot,
                std::ptr::from_ref(&body.child).addr(),
                "relocation trace must refresh self-relative payload pointers"
            );
        });
    }
}
