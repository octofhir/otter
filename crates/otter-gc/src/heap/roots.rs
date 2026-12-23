//! Heap-owned roots, registration scopes and strong marking roots.
//!
//! # Contents
//! - Frame, handle, embedder and isolate-data roots.
//! - Runtime source deduplication and collection preparation.
//!
//! # Invariants
//! - Every source is visited at most once per phase; nested owners remain live.
//! - Root visitors never allocate in this heap.
//!
//! # See also
//! - [`crate::extra_roots`].

use super::{GcHeap, PendingRoots};
use crate::RootStorage;
use crate::extra_roots::RootTrace;
use crate::handle::HandleStack;
use crate::marking::MarkingState;

impl GcHeap {
    /// Publish an interpreter for dispatch or host construction.
    /// An existing registration of that same owner already covers this work.
    ///
    /// # Safety
    /// The projection must return the heap belonging to this owner.
    /// The owner and heap must remain stationary and provide valid slots
    /// throughout the callback.
    #[inline]
    pub unsafe fn with_owner_roots<O: crate::ExtraRootSource, R>(
        owner: &mut O,
        heap: fn(&mut O) -> &mut GcHeap,
        body: impl FnOnce(&mut O) -> R,
    ) -> R {
        let registry = heap(owner).extra_roots.clone();
        // SAFETY: the owner stays stationary for this scoped entry.
        unsafe { registry.with_owner(owner, body) }
    }

    /// Retain a queue independently of the activation that stages its inputs.
    /// The queue stays on the original heap until return or unwind.
    #[inline]
    pub fn with_frame_roots<O, R>(
        owner: &mut O,
        queue: crate::FramePublication,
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

    /// Trace a borrowed source for exactly one synchronous operation.
    /// Source and owner are separate so allocating code can use the owner
    /// while the collector visits the call's rooted operands. The caller
    /// cannot retain or forget the registration guard.
    #[inline]
    pub fn with_extra_roots<O, S: crate::ExtraRootSource, R>(
        owner: &mut O,
        heap: fn(&mut O) -> &mut GcHeap,
        source: &S,
        body: impl FnOnce(&mut O) -> R,
    ) -> R {
        heap(owner)
            .extra_roots
            .clone()
            .with_source(source, || body(owner))
    }

    /// Whether any extra-roots provider is registered. The interpreter installs
    /// one (over its full runtime root set) for the duration of the dispatch
    /// loop, so a collection pulls those roots itself — callers that would
    /// otherwise snapshot the runtime root set on every allocation can skip it.
    #[must_use]
    pub fn has_extra_roots(&self) -> bool {
        !self.extra_roots.is_empty()
    }

    /// Whether `roots` is already registered as this exact source.
    ///
    /// A caller that needs one particular owner (rather than merely any
    /// transient root provider) uses this to avoid both an unsound false
    /// positive and a duplicate registration. Source identity includes the
    /// concrete dispatch thunk, so equal data addresses of different source
    /// types do not alias.
    #[must_use]
    pub fn has_extra_root_source<S: crate::ExtraRootSource>(&self, source: &S) -> bool {
        self.extra_roots.contains(source)
    }

    /// Reference to the active old-generation marking state.
    pub fn marking(&self) -> &MarkingState {
        &self.marking
    }

    /// Mutable old-generation marking state.
    pub fn marking_mut(&mut self) -> &mut MarkingState {
        &mut self.marking
    }

    pub(super) fn prepare_collection_observations(&self) {
        if let Some(data) = &self.isolate_data {
            data.prepare_collection();
        }
        self.extra_roots
            .for_each_unique(|source| source.prepare_collection(self));
    }

    pub(super) fn shade_roots(&mut self, external_visit: &mut PendingRoots<'_>) {
        let marking = &mut self.marking;
        // SAFETY: during this pause every source supplies a live target or
        // null. The marker receives a copy, never a writable root address.
        let mut mark = |target| unsafe { marking.shade_target(target) };
        self.handle_stack.mark(&mut |edge| mark(edge.raw()));
        if let Some(roots) = &self.isolate_roots {
            roots.mark(&mut |edge| mark(edge.raw()));
        }
        if let Some(data) = &self.isolate_data {
            data.visit_old_roots(&mut mark);
        }
        crate::trace::observe_edges(external_visit, &mut mark);
        self.extra_roots.for_each_unique(|source| {
            source.trace_extra_roots(&mut RootTrace::Mark(&mut |edge| mark(edge.raw())))
        });
        self.frame_root_providers.mark(&mut |edge| mark(edge.raw()));
    }
}

#[cfg(test)]
mod tests {
    use crate::{FrameRoots, GcHeap};
    use std::panic::{AssertUnwindSafe, catch_unwind};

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
        let stack = FrameRoots::<Frames>::default();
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
        let outer = FrameRoots::<Frames>::default();
        let inner = FrameRoots::<Frames>::default();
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
