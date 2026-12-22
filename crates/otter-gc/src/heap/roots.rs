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
use crate::extra_roots::{ExtraRoots, ExtraRootsGuard, RootSet};
use crate::frame_roots::FrameRoots;
use crate::handle::{GlobalHandleTable, HandleStack};
use crate::marking::MarkingState;

/// Keep the owner borrowed until its registration and nested roots are removed.
/// The body receives reborrows only and cannot forget this guard.
struct OwnerRoots<'a, O> {
    owner: &'a mut O,
    heap: fn(&mut O) -> &mut GcHeap,
    frames: usize,
    extra: usize,
}

impl<O> Drop for OwnerRoots<'_, O> {
    fn drop(&mut self) {
        let heap = (self.heap)(self.owner);
        heap.extra_roots.truncate(self.extra);
        heap.frame_root_providers.pop_to(self.frames);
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
        if gc.has_extra_root_source(source) {
            return body(owner);
        }
        let frames = gc.frame_root_providers.len();
        let extra = gc.extra_roots.len();
        let guard = OwnerRoots {
            owner,
            heap,
            frames,
            extra,
        };
        heap(guard.owner).extra_roots.push(source);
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
        let frames = gc.frame_root_providers.len();
        let extra = gc.extra_roots.len();
        let guard = OwnerRoots {
            owner,
            heap,
            frames,
            extra,
        };
        let source = ExtraRoots::new(guard.owner);
        let gc = heap(guard.owner);
        gc.frame_root_providers.push(stack);
        gc.extra_roots.push(source);
        body(guard.owner, stack)
    }

    /// Open one root-scope marker and return its provider index.
    pub(crate) fn push_root_scope(&mut self) -> usize {
        self.frame_root_providers.push_scope() - 1
    }

    /// Root `slot` for the open root scope at provider index `owner`.
    pub(crate) fn push_root_scope_slot(
        &mut self,
        owner: usize,
        slot: *mut (),
        tracer: crate::root_scope::ErasedSlotTracer,
    ) {
        self.frame_root_providers
            .push_scope_slot(owner, slot, tracer);
    }

    /// Truncate active frame-root providers back to `depth`.
    pub(crate) fn pop_frame_roots_to(&mut self, depth: usize) {
        self.frame_root_providers.pop_to(depth);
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

    /// Raw pointer to the heap's handle stack. Used by
    /// [`HandleScope::from_ptr`] to open a scope without
    /// holding an immutable borrow on the heap — the heap can
    /// continue to be mutated (`alloc`, `collect_*`,
    /// `write_barrier`) while the scope is open. The Box-owned
    /// stack has a stable address that lives as long as the
    /// `GcHeap`.
    pub fn handle_stack_ptr(&self) -> *const HandleStack {
        &*self.handle_stack as *const _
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

    /// Register an owner-managed root source until the returned guard drops.
    ///
    /// This is the standard API for VM/runtime root owners. It keeps cleanup
    /// panic-safe while allowing normal mutable heap access inside the scope.
    #[inline]
    pub fn register_extra_roots(&mut self, roots: ExtraRoots) -> ExtraRootsGuard {
        let depth = self.extra_roots.len();
        self.extra_roots.push(roots);
        ExtraRootsGuard::new(self, depth)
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
    pub fn has_extra_root_source(&self, roots: ExtraRoots) -> bool {
        self.extra_roots
            .iter()
            .any(|registered| registered.same_source(&roots))
    }

    /// Truncate the extra-roots stack back down to `depth`.
    #[doc(hidden)]
    #[inline]
    pub(crate) fn pop_extra_roots_to(&mut self, depth: usize) {
        debug_assert!(depth <= self.extra_roots.len());
        self.extra_roots.truncate(depth);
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
        for source in unique_sources(&self.extra_roots) {
            source.prepare_collection(self);
        }
    }

    pub(super) fn shade_roots(&mut self, external_visit: &mut RootSlotVisitor<'_>) {
        let marking = &mut self.marking;
        // SAFETY: during this pause every source supplies a live target or
        // null. The marker receives a copy, never a writable root address.
        let mut mark = |target| unsafe { marking.shade_target(target) };
        // SAFETY: stopped slot providers lend an initialized slot for this call.
        let mut shade = |slot: *mut RawGc| mark(unsafe { *slot });
        // SAFETY: the mutator cannot change the handle tables in this pause.
        unsafe {
            self.handle_stack.visit_slots(&mut shade);
            self.global_handles.visit_slots(&mut shade);
        }
        for slot in &self.embedder_roots {
            mark(slot.get());
        }
        if let Some(data) = &self.isolate_data {
            data.visit_old_roots(&mut mark);
        }
        // SAFETY: external and frame slots follow the same stopped contract.
        let mut shade = |slot: *mut RawGc| mark(unsafe { *slot });
        external_visit(&mut shade);
        for source in unique_sources(&self.extra_roots) {
            source.visit(RootSet::All, &mut shade);
        }
        self.frame_root_providers.trace(&mut shade);
    }
}

/// Each collection phase visits the first registration of each source.
/// Short registration stacks are scanned in place, without a temporary
/// registry copy or a second allocation for previously visited sources.
pub(super) fn unique_sources(entries: &[ExtraRoots]) -> impl Iterator<Item = &ExtraRoots> {
    entries.iter().enumerate().filter_map(|(i, source)| {
        (!entries[..i].iter().any(|prior| prior.same_source(source))).then_some(source)
    })
}
