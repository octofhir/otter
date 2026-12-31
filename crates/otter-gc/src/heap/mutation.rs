//! Payload access, cell relayout and mutator write barriers.
//!
//! # Contents
//! - [GcMut] consumes an exclusive heap borrow for one update or rooted store.
//! - [GcRef] ties a reloaded offset to its source and shared heap borrow.
//! - [WritePin] holds barrier state through edits, relayout and unwinding.
//! - [PrefixTrim] consumes one checked private slab for in-place trimming.
//! - Rooted stores and published VM slots publish fields and
//!   register their edges under a single noncollecting heap borrow.
//! - Individual and bulk stores through the existing barrier owner.
//!
//! # Invariants
//! - Payload changes re-gray a visited body even on unwind. Layout changes
//!   hold the layout lock through that notification. Callers barrier new edges.
//! - Public updates lend only primitive fields. Rooted stores select direct
//!   fields without running user code on the owner. A complete body edit
//!   requires an operation selected before the trusted VM import.
//! - Typed and raw store APIs enter the same write-barrier implementation.
//!
//! # See also
//! - [`crate::barrier`].

#[path = "publication.rs"]
pub(crate) mod publication;

#[cfg(test)]
#[path = "mutation_tests.rs"]
mod tests;

use super::GcHeap;
use crate::barrier::WriteBarrier;
use crate::compressed::{Gc, RawGc};
use crate::header::GcHeader;
use crate::store::{GcEdge, GcStore};
use crate::trace::{SafeTraceable, TraceBody};

/// A compressed read-only reference borrowed from a root. Obtain one with
/// [crate::Local::borrow] or [crate::Root::borrow]. It cannot be converted
/// back into a storage handle or used across a collecting operation.
/// A storage edge alone grants neither read nor write access.
///
/// ```compile_fail,E0599
/// use otter_gc::{GcHeap, Gc, test_support::OpaqueLeaf};
/// fn invalid(heap: &GcHeap, saved: Gc<OpaqueLeaf>) {
///     heap.read_payload(saved, |leaf| leaf.payload);
/// }
/// ```
///
/// ```compile_fail,E0599
/// use otter_gc::{GcHeap, Gc, test_support::OpaqueLeaf};
/// fn invalid(heap: &mut GcHeap, saved: Gc<OpaqueLeaf>) {
///     heap.with_payload(saved, |leaf| leaf.payload = 1);
/// }
/// ```
///
/// ```compile_fail,E0502
/// use otter_gc::{GcHeap, HandleScope, EmptyRoots, test_support::OpaqueLeaf};
/// let mut heap = GcHeap::new().unwrap();
/// let scope = HandleScope::new(heap.handle_stack());
/// let local = scope.alloc(&mut heap, OpaqueLeaf { payload: 1 }).unwrap();
/// let view = local.borrow(&heap);
/// heap.collect_minor(EmptyRoots).unwrap();
/// view.read(|leaf| leaf.payload);
/// ```
///
/// ```compile_fail,E0502
/// use otter_gc::{GcHeap, with_gc_session, test_support::OpaqueLeaf};
/// let mut heap = GcHeap::new().unwrap();
/// with_gc_session(&mut heap, |mut session| {
///     let root = session.alloc(OpaqueLeaf { payload: 1 }).unwrap();
///     let view = root.borrow(&session);
///     session.collect_full().unwrap();
///     view.read(|leaf| leaf.payload);
/// });
/// ```
#[repr(transparent)]
pub struct GcRef<'heap, T> {
    handle: Gc<T>,
    borrow: std::marker::PhantomData<&'heap GcHeap>,
}

// Shared pins may be reused only during their original heap borrow.
impl<T> Copy for GcRef<'_, T> {}
impl<T> Clone for GcRef<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

static_assertions::assert_eq_size!(GcRef<'static, ()>, Gc<()>, u32);
static_assertions::assert_not_impl_any!(GcRef<'static, ()>: Send, Sync);

impl<T: SafeTraceable> GcRef<'_, T> {
    /// The heap or compiler guard keeps this typed handle pinned. A read
    /// can only inspect the body corresponding to that same handle.
    #[inline(always)]
    pub(crate) fn with_read_pin<R>(&self, read: impl FnOnce(TraceBody<'_>) -> R) -> R {
        self.with_current_body("read_payload", read)
    }

    /// Diagnostic position of the pinned cell. This number carries no
    /// access rights and may be reused after the heap borrow ends.
    #[inline]
    pub fn offset(&self) -> u32 {
        self.handle.offset()
    }

    /// Header-inclusive extent of this live allocation, including padding
    /// between the fixed payload and its trailing storage.
    #[inline]
    pub fn size_bytes(&self) -> u32 {
        self.with_current_extent("size_bytes", |_, bytes| {
            (size_of::<crate::page::Prefix<T>>() + bytes) as u32
        })
    }

    /// Current pretenuring site, or zero for an untracked cell.
    #[inline]
    pub fn allocation_site(&self) -> u16 {
        self.inspect(GcHeader::allocation_site)
    }

    /// Whether the current cell belongs to the young generation.
    #[inline]
    pub fn is_young(&self) -> bool {
        self.inspect(GcHeader::is_young)
    }

    /// Snapshot the marking color while the cell is pinned.
    pub fn mark_color(&self) -> crate::MarkColor {
        self.inspect(GcHeader::mark_color)
    }

    /// Whether the pinned header holds a forwarding address.
    pub fn is_forwarded(&self) -> bool {
        self.inspect(GcHeader::is_forwarded)
    }

    /// Whether an old parent is scheduled for a young-generation rescan.
    #[inline]
    pub fn is_remembered(&self) -> bool {
        self.inspect(GcHeader::is_remembered)
    }

    #[inline]
    pub(crate) fn inspect<R>(&self, f: impl FnOnce(&GcHeader) -> R) -> R {
        self.with_current_body("inspect", |body| f(body.header()))
    }
}

/// Exclusive, single-use access to one live object. A pin never yields its
/// compressed handle. Only a selected primitive field is lent to an edit callback.
///
/// ```compile_fail,E0499
/// use otter_gc::{GcHeap, HandleScope, EmptyRoots, test_support::OpaqueLeaf};
/// let mut heap = GcHeap::new().unwrap();
/// let scope = HandleScope::new(heap.handle_stack());
/// let root = scope.alloc(&mut heap, OpaqueLeaf { payload: 1 }).unwrap();
/// let pin = root.borrow_mut(&mut heap);
/// heap.collect_minor(EmptyRoots).unwrap();
/// pin.update(otter_gc::gc_field!(OpaqueLeaf, payload), |n| *n = 2);
/// ```
///
/// ```compile_fail,E0382
/// use otter_gc::{GcMut, test_support::OpaqueLeaf};
/// fn twice(pin: GcMut<'_, OpaqueLeaf>) {
///     pin.update(otter_gc::gc_field!(OpaqueLeaf, payload), |n| *n = 1);
///     pin.update(otter_gc::gc_field!(OpaqueLeaf, payload), |n| *n = 2);
/// }
/// ```
pub struct GcMut<'h, T> {
    heap: &'h mut GcHeap,
    owner: Gc<T>,
}

impl<'h, T: SafeTraceable> GcMut<'h, T> {
    #[inline]
    pub(crate) fn from_local(heap: &'h mut GcHeap, root: &crate::Local<'_, T>) -> Self {
        Self {
            owner: root.current(heap),
            heap,
        }
    }

    #[inline]
    pub(super) fn from_observed(heap: &'h mut GcHeap, source: &super::Observed<T>) -> Option<Self> {
        Some(Self {
            owner: source.current(heap)?,
            heap,
        })
    }

    /// Only primitive fields are editable without a VM write capability.
    /// A traced slot must be installed from a current root.
    #[inline(always)]
    pub fn update<F: crate::Scalar, R>(
        self,
        field: crate::GcField<T, F>,
        f: impl FnOnce(&mut F) -> R,
    ) -> R {
        self.edit::<false, _>(|body| f(field.select(body)))
    }

    #[inline(always)]
    pub(crate) fn edit<const RELAYOUT: bool, R>(self, f: impl FnOnce(&mut T) -> R) -> R {
        const {
            assert!(
                !RELAYOUT || T::LAYOUT_LOCKED,
                "relayout is for layout-locked types"
            )
        };
        self.heap
            .with_write_pin(self.owner, RELAYOUT, |pin| f(pin.project()))
    }

    /// Reload the incoming slot under this same borrow before the barrier.
    #[inline]
    pub fn store_field<U: SafeTraceable>(
        self,
        source: &crate::Local<'_, U>,
        field: crate::GcField<T, impl crate::EdgeSlot<U>>,
    ) {
        let edge = source.checked_edge(self.heap);
        self.install(edge, |body, edge| *field.select(body).slot() = edge);
    }

    #[inline]
    pub(crate) fn store_optional<U: SafeTraceable>(
        self,
        source: &crate::Local<'_, U>,
        field: crate::GcField<T, Option<Gc<U>>>,
    ) {
        let edge = source.checked_edge(self.heap);
        self.install((!edge.is_null()).then_some(edge), |body, edge| {
            *field.select(body) = edge
        });
    }

    #[inline]
    pub(crate) fn install<V: GcStore, R>(
        self,
        value: V,
        install: impl FnOnce(&mut T, V) -> R,
    ) -> R {
        self.heap
            .publish_move(self.owner, value, false, |pin, value| {
                install(pin.project(), value)
            })
    }

    #[inline]
    pub(super) fn prune(
        self,
        remove_dead: impl FnOnce(&mut WritePin<'_, T>, &dyn Fn(RawGc) -> bool),
    ) {
        self.heap.marking.assert_ready_to_sweep();
        self.heap.with_write_pin(self.owner, false, |pin| {
            remove_dead(pin, &super::major::raw_is_marked)
        });
    }
}

/// One verified owner, for a single mutator edit. Construction requires
/// an exclusive heap borrow and occurs inside the required layout lock.
/// The barrier borrow and payload borrow cannot overlap.
pub(crate) struct WritePin<'phase, T> {
    body: TraceBody<'phase>,
    tail_bytes: u32,
    marking: &'phase mut crate::marking::MarkingState,
    remembered: &'phase mut Vec<RawGc>,
    ty: std::marker::PhantomData<fn(T) -> T>,
}

const _: () = assert!(size_of::<WritePin<'_, ()>>() == 24);

impl<'phase, T> WritePin<'phase, T> {
    #[inline(always)]
    pub(crate) fn tail_bytes(&self) -> usize {
        self.tail_bytes as usize
    }

    #[inline(always)]
    pub(super) fn record_store(&mut self, value: &impl GcStore) {
        WriteBarrier::publish(self.body.header(), self.marking, self.remembered, value);
    }

    #[inline(always)]
    fn barrier(&mut self) -> WriteBarrier<'_> {
        WriteBarrier::new(self.body.header(), self.marking, self.remembered)
    }

    #[inline(always)]
    pub(super) fn header(&self) -> &GcHeader {
        self.body.header()
    }

    #[inline(always)]
    pub(crate) fn body(&mut self) -> &mut TraceBody<'phase> {
        &mut self.body
    }
}

impl<T> Drop for WritePin<'_, T> {
    #[inline]
    fn drop(&mut self) {
        // Even a partial edit must be revisited before marking finishes.
        if self.marking.mutator_phase() {
            self.marking.regray_changed(&self.body);
        }
    }
}

impl GcHeap {
    // Registry indices are cursors, never identities. Reload the registry's
    // own edge on every call and keep the resulting pin under this borrow.
    fn marked_entry<T: SafeTraceable>(
        &self,
        entries: &[RawGc],
        index: usize,
    ) -> Option<GcRef<'_, T>> {
        let raw = *entries.get(index)?;
        let handle = Gc::from_heap(self, raw)?;
        self.is_marked(raw).then(|| GcRef::pinned(handle))
    }

    /// Borrow a marked weak collection during the stopped fixpoint.
    pub fn marked_ephemeron<T: SafeTraceable>(&self, index: usize) -> Option<GcRef<'_, T>> {
        self.marked_entry(self.ephemeron_tables(), index)
    }

    /// Borrow a marked weak reference during weak processing.
    pub fn marked_weak_ref<T: SafeTraceable>(&self, index: usize) -> Option<GcRef<'_, T>> {
        self.marked_entry(self.weak_refs(), index)
    }

    /// Borrow a marked registry before sweep clears mark bits.
    pub fn marked_finalization_registry<T: SafeTraceable>(
        &self,
        index: usize,
    ) -> Option<GcRef<'_, T>> {
        self.marked_entry(self.finalization_registries(), index)
    }

    /// Edit the current registry at a cleanup checkpoint after sweep.
    pub fn finalization_registry_mut<T: SafeTraceable>(
        &mut self,
        index: usize,
    ) -> Option<GcMut<'_, T>> {
        let owner = Gc::from_heap(self, *self.finalization_registries().get(index)?)?;
        Some(GcMut { heap: self, owner })
    }
}

impl<'h, T: SafeTraceable> GcRef<'h, T> {
    /// While the allocation reservation is still held, a shared tail
    /// can use its installed layout for the first barrier walk.
    #[inline(always)]
    pub(super) fn from_installed(
        slot: &crate::page::Installed<'h, T, impl crate::heap::TailSlot>,
    ) -> Self {
        Self::pinned(Gc::from_installed(slot))
    }

    #[inline(always)]
    fn pinned(handle: Gc<T>) -> Self {
        Self {
            handle,
            borrow: std::marker::PhantomData,
        }
    }

    #[inline]
    pub(crate) fn from_local(heap: &'h GcHeap, root: &'h crate::Local<'_, T>) -> Self {
        Self::pinned(root.current(heap))
    }

    #[inline]
    pub(crate) fn from_session<'iso>(
        root: &'h crate::Root<'iso, T>,
        session: &'h crate::GcSession<'iso, '_>,
    ) -> Self {
        Self::pinned(Gc::from_session_root(root, session))
    }

    #[inline]
    pub(super) fn from_observed(heap: &'h GcHeap, owner: &super::Observed<T>) -> Option<Self> {
        Some(Self::pinned(owner.current(heap)?))
    }
}

impl<T: SafeTraceable> GcMut<'_, T> {
    /// Clear optional storage. Drop the previous value after releasing the
    /// write pin, without exporting an unrooted field to the caller.
    #[inline]
    pub fn clear_optional<V>(self, field: crate::GcField<T, Option<V>>) {
        drop(self.edit::<false, _>(|body| field.select(body).take()));
    }

    /// Store a non-null rooted field beside associated edges. Both slots
    /// are reloaded before borrowing the payload. Even a partial edit on
    /// unwind has already published its barriers.
    #[inline]
    pub(crate) fn store_field_with<U: SafeTraceable, V: GcStore>(
        self,
        source: &crate::Local<'_, U>,
        values: V,
        field: impl FnOnce(&mut T, V) -> &mut Gc<U>,
    ) {
        let GcMut { heap, owner } = self;
        let edge = source.current(heap);
        heap.with_write_pin(owner, false, |pin| {
            let mut barrier = pin.barrier();
            barrier.record_store(&edge);
            barrier.record_store(&values);
            *field(pin.project(), values) = edge;
        });
    }

    /// Move a group of fields under one barrier. Trace only the incoming
    /// fields, using their ordinary slot walk. No walk is needed if the
    /// owner is already remembered and no marking cycle is active.
    /// The installer must publish only edges supplied by the walk.
    #[inline]
    pub(crate) fn store_traced<V>(
        self,
        mut incoming: V,
        trace: impl FnOnce(&mut V, &mut crate::BodyTracer<'_>),
        install: impl FnOnce(&mut T, V),
    ) {
        let GcMut { heap, owner } = self;
        heap.with_write_pin(owner, false, |pin| {
            let mut barrier = pin.barrier();
            if barrier.active() {
                crate::trace::observe_edges(
                    |visitor| trace(&mut incoming, visitor),
                    |edge| {
                        if let Some(edge) = GcEdge::from_raw(edge) {
                            barrier.record(edge);
                        }
                    },
                );
            }
            install(pin.project(), incoming);
        });
    }

    /// Publish the fixed parent edge and a zero scalar index under one lock.
    #[inline]
    fn store_relayout(self, source: &crate::Local<'_, T>, prepare: impl FnOnce(&mut T, Gc<T>)) {
        const {
            assert!(T::LAYOUT_LOCKED);
        }
        let GcMut { heap, owner } = self;
        let edge = source.current(heap);
        heap.with_write_pin(owner, true, |pin| {
            pin.record_store(&edge);
            pin.write_bytes(0, &0u32.to_ne_bytes(), |body| prepare(body, edge));
        });
    }
}

impl GcHeap {
    /// Query the generation of a current handle on this heap.
    #[inline]
    pub fn is_young<T: ?Sized>(&self, handle: Gc<T>) -> bool {
        self.verify_access(handle);
        handle.with_header(GcHeader::is_young).unwrap_or(false)
    }

    /// Diagnostic: read the header type tag behind a handle without
    /// touching the payload. `None` for null handles.
    pub fn debug_header_tag<T: SafeTraceable>(&self, handle: Gc<T>) -> Option<u8> {
        self.raw_type_tag(handle.raw())
    }

    // Fault injection in collector tests deliberately bypasses root issuance.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn borrow_current<T: SafeTraceable>(&self, handle: Gc<T>) -> GcRef<'_, T> {
        self.verify_access(handle);
        GcRef {
            handle,
            borrow: std::marker::PhantomData,
        }
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn edit_current<const RELAYOUT: bool, T: SafeTraceable, R>(
        &mut self,
        handle: Gc<T>,
        f: impl FnOnce(&mut T) -> R,
    ) -> R {
        self.with_write_pin(handle, RELAYOUT, |pin| f(pin.project()))
    }
}

/// The mutator owns the only reference. The leading word fits the
/// tail and the cell is absent from address-indexed collection work.
pub(crate) struct PrefixTrim<'a, T> {
    body: TraceBody<'a>,
    repair: fn(&mut T),
}

impl<'a, T> PrefixTrim<'a, T> {
    pub(crate) fn into_parts(self) -> (TraceBody<'a>, fn(&mut T)) {
        (self.body, self.repair)
    }
}

impl GcHeap {
    #[cfg(test)]
    #[inline]
    pub(crate) fn store_field<T: SafeTraceable, V: GcStore>(
        &mut self,
        owner: Gc<T>,
        value: V,
        field: impl FnOnce(&mut T) -> &mut V,
    ) {
        self.publish_move(owner, value, false, |pin, value| {
            *field(pin.project()) = value
        });
    }

    #[inline]
    pub(super) fn publish_move<T: SafeTraceable, V: GcStore, R>(
        &mut self,
        owner: Gc<T>,
        value: V,
        lock_layout: bool,
        install: impl FnOnce(&mut WritePin<'_, T>, V) -> R,
    ) -> R {
        self.with_write_pin(owner, lock_layout, |pin| {
            pin.record_store(&value);
            install(pin, value)
        })
    }

    /// A write receives no allocation or collection authority. Plain
    /// updates need no barrier construction. Rooted stores opt in once.
    #[inline(always)]
    fn with_write_pin<T: SafeTraceable, R>(
        &mut self,
        handle: Gc<T>,
        relayout: bool,
        edit: impl FnOnce(&mut WritePin<'_, T>) -> R,
    ) -> R {
        self.verify_access(handle);
        let context = if relayout {
            "with_payload_relayout"
        } else {
            "with_payload"
        };
        // An exclusive fixed-body edit must also exclude background
        // handle loads, even when the layout itself stays unchanged.
        let lock = (relayout && self.marking.is_marking())
            || (T::SNAPSHOT_HANDLES && self.marking.is_concurrent());
        GcRef::pinned(handle).with_edit_extent(context, lock, |body, tail_bytes| {
            edit(&mut WritePin {
                body,
                tail_bytes: u32::try_from(tail_bytes).expect("pinned tail extent"),
                marking: &mut self.marking,
                remembered: &mut self.remembered_parents,
                ty: std::marker::PhantomData,
            })
        })
    }

    /// Bind the parent once for the whole noncollecting store.
    #[inline]
    fn with_barrier<T: ?Sized>(
        &mut self,
        parent: Gc<T>,
        store: impl FnOnce(&mut WriteBarrier<'_>),
    ) {
        self.verify_access(parent);
        parent.with_header(|header| {
            store(&mut WriteBarrier::new(
                header,
                &mut self.marking,
                &mut self.remembered_parents,
            ));
        });
    }

    /// Record a pointer-field store to the parent or its owned side storage.
    #[inline]
    pub fn write_barrier<T: ?Sized, U: ?Sized>(&mut self, parent: Gc<T>, child: Gc<U>) {
        if let Some(edge) = GcEdge::from_gc(child) {
            self.with_barrier(parent, |barrier| barrier.record(edge));
        }
    }

    /// Record the outgoing edges established by storing `value` into
    /// `parent`. The heap tracks the owner regardless of the slot's location.
    pub fn record_write<T: ?Sized, V: GcStore + ?Sized>(&mut self, parent: Gc<T>, value: &V) {
        self.verify_access(parent);
        parent.with_header(|header| {
            WriteBarrier::publish(
                header,
                &mut self.marking,
                &mut self.remembered_parents,
                value,
            );
        });
    }

    /// During marking every edge participates. Otherwise stop once the
    /// parent no longer needs a remembered-set entry.
    pub fn record_bulk_writes<T: ?Sized, V: GcStore>(
        &mut self,
        parent: Gc<T>,
        values: impl IntoIterator<Item = V>,
    ) {
        self.with_barrier(parent, |barrier| {
            if !barrier.active() {
                return;
            }
            for value in values {
                barrier.record_store(&value);
                if !barrier.active() {
                    break;
                }
            }
        });
    }

    /// Address of the incremental-marking flag byte.
    ///
    /// The insertion half of the write barrier fires only
    /// while a marking cycle is in progress. Compiled code tests that one byte
    /// inline so an ordinary pointer store never leaves generated code.
    #[must_use]
    pub fn marking_flag_addr(&self) -> *const u8 {
        self.marking.marking_flag_addr()
    }
}

#[test]
fn bulk_remembering_does_not_stop_insertion_shading() {
    use crate::HandleScope;
    use crate::test_support::{OpaqueLeaf, OpaquePair};

    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let parent = scope.local(
        heap.alloc_old(OpaquePair {
            first: crate::Gc::null(),
            second: crate::Gc::null(),
        })
        .unwrap(),
    );
    let first = scope
        .alloc_old(&mut heap, OpaqueLeaf { payload: 1 })
        .unwrap();
    let next = scope
        .alloc_old(&mut heap, OpaqueLeaf { payload: 2 })
        .unwrap();
    let young = scope.alloc(&mut heap, OpaqueLeaf { payload: 3 }).unwrap();

    // Keep roots white and the queue local to isolate the insertion barrier.
    heap.marking.start_cycle();
    for (old, pending) in [
        (first.load(&heap), 1),
        (next.load(&heap), 2),
        (next.load(&heap), 2),
    ] {
        parent.borrow_mut(&mut heap).edit::<false, _>(|pair| {
            pair.first = young.raw().erase();
            pair.second = old.erase();
        });
        heap.record_bulk_writes(parent.load(&heap), [young.load(&heap), old]);
        assert_eq!(heap.remembered_parents.as_slice(), &[parent.raw()]);
        assert_eq!(heap.marking.pending(), pending);
    }
    heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
    heap.sweep_phase();
}
