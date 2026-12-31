//! Heap-owned roots, registration scopes and strong marking roots.
//!
//! # Contents
//! - Frame, handle, embedder and isolate-data roots.
//! - Collection preparation on heap-owned stores only.
//!
//! # Invariants
//! - Every source is visited at most once per phase; nested owners remain live.
//! - Root visitors never allocate in this heap.
//!
//! # See also
//! - [`crate::extra_roots`].

#![forbid(unsafe_code)]

use super::{GcHeap, PendingRoots};
use crate::RootStorage;
use crate::extra_roots::RootTrace;
use crate::handle::HandleStack;
use crate::marking::MarkingState;

impl GcHeap {
    /// Retain a queue independently of the activation that stages its inputs.
    /// The queue stays on the original heap until return or unwind.
    #[inline]
    pub fn with_frame_roots<O, R>(
        owner: &mut O,
        queue: crate::RootPublication,
        heap: fn(&mut O) -> &mut GcHeap,
        body: impl FnOnce(&mut O) -> R,
    ) -> R {
        heap(owner)
            .frame_root_providers
            .clone()
            .scoped(queue, || body(owner))
    }

    /// `true` when an active interpreter frame stack is registered.
    #[must_use]
    pub fn has_frame_root_providers(&self) -> bool {
        !self.frame_root_providers.is_empty()
    }

    /// Borrow the heap's handle stack.
    pub fn handle_stack(&self) -> &HandleStack {
        &self.handle_stack
    }

    /// Borrow the installed root set if its concrete type matches.
    #[inline]
    pub fn isolate_roots<T: crate::RootStorage>(&self) -> Option<&T> {
        (self.isolate_roots.as_deref()? as &dyn std::any::Any).downcast_ref()
    }

    /// Initialize the root set on first use and borrow it exclusively.
    ///
    /// # Panics
    /// A different root layout was already installed on this heap.
    #[inline]
    pub fn isolate_roots_mut<T: crate::RootStorage + Default>(&mut self) -> &mut T {
        let roots = self
            .isolate_roots
            .get_or_insert_with(|| Box::<T>::default());
        (roots.as_mut() as &mut dyn std::any::Any)
            .downcast_mut()
            .expect("a heap has one isolate root layout")
    }

    /// Take ownership of the embedder's per-isolate state for the heap's
    /// life. Its old-space handles are roots of every marking from here on.
    ///
    /// # Panics
    /// When the heap already holds a value.
    pub fn install_isolate_data<T: crate::isolate_data::IsolateData>(&mut self, data: T) {
        assert!(
            self.isolate_data.is_none(),
            "a heap owns one isolate data value"
        );
        self.isolate_data = Some(crate::isolate_data::IsolateDataSlot::new(data));
    }

    /// The per-isolate state, when it was installed as `T`.
    #[inline]
    #[must_use]
    pub fn isolate_data<T: crate::isolate_data::IsolateData>(&self) -> Option<&T> {
        self.isolate_data.as_ref()?.get()
    }

    /// [`Self::isolate_data`] for mutation.
    #[inline]
    pub fn isolate_data_mut<T: crate::isolate_data::IsolateData>(&mut self) -> Option<&mut T> {
        self.isolate_data.as_mut()?.get_mut()
    }

    /// Reference to the active old-generation marking state.
    pub fn marking(&self) -> &MarkingState {
        &self.marking
    }

    pub(super) fn prepare_collection_observations(&self) {
        if let Some(data) = &self.isolate_data {
            data.prepare_collection();
        }
        if let Some(roots) = &self.isolate_roots {
            roots.prepare_collection(self);
        }
    }

    pub(super) fn shade_roots(&mut self, external_visit: &mut PendingRoots<'_>) {
        let marking = &mut self.marking;
        let mut mark = |edge: crate::GcEdge| edge.mark(marking);
        self.handle_stack.mark(&mut mark);
        if let Some(roots) = &self.isolate_roots {
            roots.mark(&mut mark);
        }
        let mut visit = |target| {
            if let Some(edge) = crate::GcEdge::from_raw(target) {
                mark(edge);
            }
        };
        if let Some(data) = &self.isolate_data {
            data.visit_old_roots(&mut visit);
        }
        crate::trace::observe_edges(external_visit, &mut visit);
        self.extra_roots
            .for_each_unique(|source| source.trace_extra_roots(&mut RootTrace::Mark(&mut mark)));
        self.frame_root_providers.mark(&mut mark);
    }
}

#[cfg(test)]
mod tests {
    use crate::{GcHeap, RootBuffer};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn observation_preparation_precedes_minor_mark_and_sweep_work() {
        use crate::{Gc, test_support::OpaqueLeaf};
        use std::cell::Cell;

        #[derive(Default)]
        struct Observations {
            sweeps: Cell<usize>,
            pending: Cell<Option<Gc<OpaqueLeaf>>>,
            observed: Cell<u64>,
            preparations: Cell<usize>,
        }
        impl crate::RootStorage for Observations {
            fn sweep_weak(&self, _: &GcHeap) {
                self.sweeps.set(self.sweeps.get() + 1);
            }
            fn mark(&self, _: &mut dyn FnMut(crate::GcEdge)) {
                assert!(self.pending.get().is_none());
            }

            fn prepare_collection(&self, heap: &GcHeap) {
                self.preparations.set(self.preparations.get() + 1);
                if let Some(handle) = self.pending.take() {
                    self.observed
                        .set(heap.borrow_current(handle).read(|body| body.payload));
                }
            }
            fn relocate(&mut self, _: &mut crate::RootRelocator<'_>) {
                assert!(
                    self.pending.get().is_none(),
                    "observations must not enter tracing"
                );
            }
        }
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        fn sample(heap: &mut GcHeap, payload: u64) {
            let sample = heap.alloc(OpaqueLeaf { payload }).unwrap();
            heap.isolate_roots_mut::<Observations>()
                .pending
                .set(Some(sample));
        }
        fn check(heap: &GcHeap, payload: u64, sweeps: usize) {
            let source = heap.isolate_roots::<Observations>().unwrap();
            assert_eq!(source.observed.get(), payload);
            assert_eq!(source.sweeps.get(), sweeps);
            assert!(source.pending.get().is_none());
        }
        sample(&mut heap, 11);
        heap.collect_minor(crate::EmptyRoots).unwrap();
        check(&heap, 11, 0);
        assert_eq!(
            heap.isolate_roots::<Observations>()
                .unwrap()
                .preparations
                .get(),
            1
        );
        sample(&mut heap, 22);
        heap.start_incremental_mark_phase(&mut |_| {}).unwrap();
        check(&heap, 22, 0);
        sample(&mut heap, 30);
        let _ = heap.incremental_mark_step(1);
        check(&heap, 30, 0);
        sample(&mut heap, 33);
        heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
        check(&heap, 33, 0);
        let sample = heap
            .alloc_old_diagnostic(OpaqueLeaf { payload: 44 })
            .unwrap();
        heap.isolate_roots_mut::<Observations>()
            .pending
            .set(Some(sample));
        heap.sweep_phase();
        check(&heap, 44, 1);
        heap.collect_full(&mut |_| {}).unwrap();
        check(&heap, 44, 2);
        assert!(!heap.has_extra_roots());
    }

    #[test]
    fn isolate_weak_slots_follow_survivors_and_expire_without_a_dispatch() {
        use crate::compressed::RawGc;
        use crate::test_support::OpaqueLeaf;
        use std::cell::Cell;
        struct Slots(Cell<RawGc>);
        impl Default for Slots {
            fn default() -> Self {
                Self(Cell::new(RawGc::NULL))
            }
        }
        impl crate::RootStorage for Slots {
            fn mark(&self, _: &mut dyn FnMut(crate::GcEdge)) {}
            fn relocate(&mut self, _: &mut crate::RootRelocator<'_>) {}
            fn process_weak(&self, resolve: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
                self.0.set(resolve(self.0.get()).unwrap_or(RawGc::NULL));
            }
        }
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let mut live = heap.alloc(OpaqueLeaf { payload: 32 }).unwrap();
        let before = live.raw();
        heap.isolate_roots_mut::<Slots>().0.set(before);
        let observed = |heap: &GcHeap| heap.isolate_roots::<Slots>().unwrap().0.get();
        heap.collect_minor_with_roots(&mut |visitor| visitor.handle(&mut live))
            .unwrap();
        assert_ne!(live.raw(), before);
        assert_eq!(observed(&heap), live.raw());
        heap.collect_full(&mut |visitor| visitor.handle(&mut live))
            .unwrap();
        assert_eq!(observed(&heap), live.raw());
        heap.mark_phase(&mut |_| {}).unwrap();
        heap.sweep_phase();
        assert_eq!(observed(&heap), RawGc::NULL);
        let dead = heap.alloc(OpaqueLeaf { payload: 9 }).unwrap();
        heap.isolate_roots_mut::<Slots>().0.set(dead.raw());
        heap.collect_minor(crate::EmptyRoots).unwrap();
        assert_eq!(observed(&heap), RawGc::NULL);
        assert!(!heap.has_extra_roots());
    }

    struct Owner(GcHeap);
    #[derive(Default)]
    struct Frames(usize);
    impl crate::RootStorage for Frames {
        fn mark(&self, _: &mut dyn FnMut(crate::GcEdge)) {}
        fn relocate(&mut self, _: &mut crate::RootRelocator<'_>) {
            self.0 += 1;
        }
    }

    #[test]
    fn detached_registration_follows_the_original_heap_on_unwind() {
        let mut owner = Owner(GcHeap::new().unwrap());
        let stack = RootBuffer::<Frames>::default();
        let mut other = GcHeap::new().unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| {
            GcHeap::with_frame_roots(
                &mut owner,
                stack.publication(),
                |o| &mut o.0,
                |owner| {
                    std::mem::swap(&mut owner.0, &mut other);
                    assert!(!owner.0.has_frame_root_providers());
                    other.collect_minor(crate::EmptyRoots).unwrap();
                    panic!("detached");
                },
            );
        }));
        assert!(result.is_err());
        assert!(!other.has_frame_root_providers());
        other.collect_minor(crate::EmptyRoots).unwrap();
        assert_eq!(stack.read(|f| f.0), 1);
    }

    #[test]
    fn nested_unwind_removes_only_the_inner_registration() {
        let mut owner = Owner(GcHeap::new().unwrap());
        let outer = RootBuffer::<Frames>::default();
        let inner = RootBuffer::<Frames>::default();
        GcHeap::with_frame_roots(
            &mut owner,
            outer.publication(),
            |o| &mut o.0,
            |owner| {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    GcHeap::with_frame_roots(
                        owner,
                        inner.publication(),
                        |o| &mut o.0,
                        |owner| {
                            GcHeap::with_frame_roots(
                                owner,
                                outer.publication(),
                                |o| &mut o.0,
                                |owner| {
                                    owner.0.collect_minor(crate::EmptyRoots).unwrap();
                                    panic!("inner");
                                },
                            );
                        },
                    );
                }));
                assert!(result.is_err());
                assert!(owner.0.has_frame_root_providers());
                owner.0.collect_minor(crate::EmptyRoots).unwrap();
            },
        );
        assert_eq!(outer.read(|f| f.0), 2);
        assert_eq!(inner.read(|f| f.0), 1);
        assert!(!owner.0.has_frame_root_providers());
        assert!(!owner.0.has_extra_roots());
    }
}
