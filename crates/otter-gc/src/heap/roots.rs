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

use super::{GcHeap, RootSlotVisitor};
use crate::compressed::RawGc;
use crate::extra_roots::{ExtraRoots, RootSet};
use crate::frame_roots::FrameRoots;
use crate::handle::{GlobalHandleTable, HandleStack};
use crate::marking::MarkingState;

/// Keep the owner borrowed until its registration and nested roots are removed.
/// The body receives reborrows only and cannot forget this guard.
struct OwnerRoots<'a, O> {
    owner: &'a mut O,
    heap: fn(&mut O) -> &mut GcHeap,
    frames: crate::frame_roots::Checkpoint,
    extra: u64,
}

impl<O> Drop for OwnerRoots<'_, O> {
    fn drop(&mut self) {
        let heap = (self.heap)(self.owner);
        heap.extra_roots.restore(self.extra);
        heap.frame_root_providers.pop_to(&self.frames);
    }
}

impl GcHeap {
    /// Publish an interpreter outside dispatch while its builder runs.
    /// An existing registration of that same owner already covers this work.
    ///
    /// # Safety
    /// The projection must always return the same heap without panicking.
    /// The owner and heap must remain stationary and provide valid slots
    /// throughout the callback, as for [`Self::with_frame_roots`].
    #[inline]
    pub unsafe fn with_owner_roots<O: crate::ExtraRootSource, R>(
        owner: &mut O,
        heap: fn(&mut O) -> &mut GcHeap,
        body: impl FnOnce(&mut O) -> R,
    ) -> R {
        let source = ExtraRoots::new(owner);
        let gc = heap(owner);
        if gc.extra_roots.contains(source) {
            return body(owner);
        }
        let frames = gc.frame_root_providers.checkpoint();
        let extra = gc.extra_roots.checkpoint();
        let guard = OwnerRoots {
            owner,
            heap,
            frames,
            extra,
        };
        let _source = heap(guard.owner).extra_roots.register(source);
        body(guard.owner)
    }

    /// Publish one active frame stack and its interpreter for a dispatch.
    /// Both registrations end before the caller regains either borrow,
    /// including on an early return or Rust unwind.
    ///
    /// # Safety
    /// `heap` must always project the same heap without panicking. The body
    /// must keep the owner, heap and stack in place and preserve enclosing
    /// registrations. During a synchronous root walk no conflicting references
    /// may be used and both tracers must supply valid, writable GC slots.
    #[inline]
    pub unsafe fn with_frame_roots<O: crate::ExtraRootSource, S: FrameRoots + 'static, R>(
        owner: &mut O,
        stack: &mut S,
        heap: fn(&mut O) -> &mut GcHeap,
        body: impl FnOnce(&mut O, &mut S) -> R,
    ) -> R {
        let gc = heap(owner);
        let frames = gc.frame_root_providers.checkpoint();
        let extra = gc.extra_roots.checkpoint();
        let guard = OwnerRoots {
            owner,
            heap,
            frames,
            extra,
        };
        let source = ExtraRoots::new(guard.owner);
        let gc = heap(guard.owner);
        gc.frame_root_providers.push(stack);
        let _source = gc.extra_roots.register(source);
        body(guard.owner, stack)
    }

    pub(crate) fn open_root_scope(&self) -> crate::RootScope {
        self.frame_root_providers.open_scope()
    }

    /// Visit every active interpreter frame-stack root provider.
    pub fn trace_frame_root_providers(&self, visitor: &mut dyn FnMut(*mut RawGc)) {
        self.frame_root_providers.trace(visitor);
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

    /// Visit every embedder root slot, filled or not, in index order: the
    /// fixed-shape walk a heap snapshot captures and restores.
    pub fn visit_embedder_root_slots(&self, visitor: &mut dyn FnMut(*mut RawGc)) {
        for slot in &self.embedder_roots {
            visitor(slot.as_ptr());
        }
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
        let _registration = heap(owner).extra_roots.register(ExtraRoots::new(source));
        body(owner)
    }

    #[cfg(test)]
    pub(crate) fn register_test_source(
        &mut self,
        roots: ExtraRoots,
    ) -> crate::extra_roots::ExtraRootsGuard {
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
        self.extra_roots.contains(ExtraRoots::new(source))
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

    pub(super) fn shade_roots(&mut self, external_visit: &mut RootSlotVisitor<'_>) {
        let marking = &mut self.marking;
        // SAFETY: during this pause every source supplies a live target or
        // null. The marker receives a copy, never a writable root address.
        let mut mark = |target| unsafe { marking.shade_target(target) };
        // SAFETY: stopped slot providers lend an initialized slot for this call.
        let mut shade = |slot: *mut RawGc| mark(unsafe { *slot });
        self.handle_stack.visit_slots(&mut shade);
        self.global_handles.visit_slots(&mut shade);
        for slot in &self.embedder_roots {
            mark(slot.get());
        }
        if let Some(data) = &self.isolate_data {
            data.visit_old_roots(&mut mark);
        }
        // SAFETY: external and frame slots follow the same stopped contract.
        let mut shade = |slot: *mut RawGc| mark(unsafe { *slot });
        external_visit(&mut shade);
        self.extra_roots
            .for_each_unique(|source| source.visit(RootSet::All, &mut shade));
        self.frame_root_providers.trace(&mut shade);
    }
}
