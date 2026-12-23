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
use crate::compressed::RawGc;
use crate::extra_roots::RootTrace;
use crate::handle::{GlobalHandleTable, HandleStack};
use crate::marking::MarkingState;

impl GcHeap {
    /// Publish an interpreter outside dispatch while its builder runs.
    /// An existing registration of that same owner already covers this work.
    ///
    /// # Safety
    /// The projection must return the heap belonging to this owner.
    /// The owner and heap must remain stationary and provide valid slots
    /// throughout the callback, as for [`Self::with_frame_roots`].
    #[inline]
    pub unsafe fn with_owner_roots<O: crate::ExtraRootSource, R>(
        owner: &mut O,
        heap: fn(&mut O) -> &mut GcHeap,
        body: impl FnOnce(&mut O) -> R,
    ) -> R {
        let registry = heap(owner).extra_roots.clone();
        if registry.contains(owner) {
            return body(owner);
        }
        // SAFETY: the owner stays stationary for this scoped entry.
        unsafe { registry.with_owner(owner, body) }
    }

    /// Publish one active frame stack and its interpreter for a dispatch.
    /// Both registrations end before the caller regains either borrow,
    /// including on an early return or Rust unwind.
    ///
    /// # Safety
    /// `heap` must project the owner's heap. The body
    /// must keep the owner, heap and stack in place and preserve enclosing
    /// registrations. During a synchronous root walk no conflicting references
    /// may be used. The stack must report the same edges in both phases.
    #[inline]
    pub unsafe fn with_frame_roots<O: crate::ExtraRootSource, S: crate::ExtraRootSource, R>(
        owner: &mut O,
        stack: &mut S,
        heap: fn(&mut O) -> &mut GcHeap,
        body: impl FnOnce(&mut O, &mut S) -> R,
    ) -> R {
        let gc = heap(owner);
        let frames = gc.frame_root_providers.clone();
        let runtime = gc.extra_roots.clone();
        // SAFETY: the caller keeps both owners stationary during dispatch.
        // Each registration removes itself without borrowing the heap again.
        unsafe {
            frames.with_owner(stack, |stack| {
                runtime.with_owner(owner, |owner| body(owner, stack))
            })
        }
    }

    /// Borrow queued inputs without giving the operation mutable access
    /// to the detached stack. Only strong edges are visited for frame sources.
    #[inline]
    pub fn with_detached_frame_roots<O, S: crate::ExtraRootSource, R>(
        owner: &mut O,
        stack: &S,
        heap: fn(&mut O) -> &mut GcHeap,
        body: impl FnOnce(&mut O) -> R,
    ) -> R {
        let _registration = heap(owner).frame_root_providers.register(stack);
        body(owner)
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

    /// Borrow the heap's global handle table for crate-internal
    /// rooting APIs.
    pub(crate) fn global_handles(&self) -> &GlobalHandleTable {
        &self.global_handles
    }

    /// The handle in embedder root slot `index`; null until set.
    #[must_use]
    pub fn embedder_root(&self, index: usize) -> RawGc {
        self.embedder_roots[index].get()
    }

    /// Keep `raw` alive in embedder root slot `index`.
    pub fn set_embedder_root(&self, index: usize, raw: RawGc) {
        self.embedder_roots[index].set(raw);
    }

    /// Fixed snapshot positions, including currently empty embedder roots.
    pub fn embedder_root_count(&self) -> usize {
        self.embedder_roots.len()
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
        let _registration = heap(owner).extra_roots.register(source);
        body(owner)
    }

    #[cfg(test)]
    pub(crate) fn register_test_source<'a, S: crate::ExtraRootSource>(
        &mut self,
        roots: &'a S,
    ) -> crate::extra_roots::ExtraRootsGuard<'a> {
        self.extra_roots.register(roots)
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
        crate::handle::StrongRoots {
            locals: &self.handle_stack,
            globals: &self.global_handles,
            embedder: &self.embedder_roots,
        }
        .mark(&mut mark);
        if let Some(data) = &self.isolate_data {
            data.visit_old_roots(&mut mark);
        }
        crate::trace::observe_edges(external_visit, &mut mark);
        self.extra_roots.for_each_unique(|source| {
            source.trace_extra_roots(&mut RootTrace::Mark(&mut |edge| mark(edge.raw())))
        });
        self.frame_root_providers.for_each_unique(|source| {
            source.trace_extra_roots(&mut RootTrace::Mark(&mut |edge| mark(edge.raw())))
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::{ExtraRootSource, GcHeap, RootTrace};
    use std::cell::Cell;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    struct Owner(GcHeap);
    impl ExtraRootSource for Owner {
        fn trace_extra_roots(&self, _: &mut RootTrace<'_>) {}
    }

    #[derive(Default)]
    struct Frames(Cell<usize>);
    impl ExtraRootSource for Frames {
        fn trace_extra_roots(&self, trace: &mut RootTrace<'_>) {
            if matches!(trace, RootTrace::Relocate(_)) {
                self.0.set(self.0.get() + 1);
            }
        }
    }

    #[test]
    fn detached_registration_follows_the_original_heap_on_unwind() {
        let mut owner = Owner(GcHeap::new().unwrap());
        let stack = Frames::default();
        let mut other = GcHeap::new().unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| {
            GcHeap::with_detached_frame_roots(
                &mut owner,
                &stack,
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
        assert_eq!(stack.0.get(), 1);
    }

    #[test]
    fn nested_unwind_removes_only_the_inner_registration() {
        let mut owner = Owner(GcHeap::new().unwrap());
        let mut outer = Frames::default();
        let mut inner = Frames::default();
        // SAFETY: neither scope replaces the heap or stack, and the test
        // tracers only count synchronous visits without exposing any slots.
        unsafe {
            GcHeap::with_frame_roots(
                &mut owner,
                &mut outer,
                |o| &mut o.0,
                |owner, _| {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        GcHeap::with_frame_roots(
                            owner,
                            &mut inner,
                            |o| &mut o.0,
                            |owner, _| {
                                owner.0.collect_minor(crate::EmptyRoots).unwrap();
                                panic!("inner");
                            },
                        );
                    }));
                    assert!(result.is_err());
                    assert!(owner.0.has_extra_roots());
                    owner.0.collect_minor(crate::EmptyRoots).unwrap();
                },
            );
        }
        assert_eq!(outer.0.get(), 2);
        assert_eq!(inner.0.get(), 1);
        assert!(!owner.0.has_frame_root_providers());
        assert!(!owner.0.has_extra_roots());
    }
}
