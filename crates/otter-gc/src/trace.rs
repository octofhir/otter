//! Type-tag → trace function dispatch table.
//!
//! Tracing is the hot path of every GC cycle. Phase-1 dispatch is a
//! single indexed load + indirect call: the [`TraceTable`] is a
//! `[Option<TraceFn>; 256]` keyed by [`crate::header::GcHeader::type_tag`]
//! — no `Box<dyn>`, no `dyn Any`, no downcast.
//!
//! # Contents
//!
//! - [`TraceFn`] / [`EphemeronTraceFn`] — function-pointer
//!   signatures stored in the table.
//! - [`BodyTracer`] — exclusive field borrows for [`SafeTraceable`] bodies.
//! - [`SlotVisitor`] — visitor type alias the marker / scavenger
//!   pass to a `TraceFn`. Each call hands the visitor a `*mut
//!   RawGc` so the GC can update the slot in place when an object
//!   moves. A concurrent visitor receives an already read offset by value.
//! - [`TraceTable`] — the 256-entry dispatch array; `register::<T>`
//!   is the public entry point. It also keeps the concurrent-marking visit
//!   of each type that opted in.
//!
//! # Invariants
//!
//! - Each tag identifies one Rust type. Registration and typed inspection
//!   use TypeId because distinct types can share machine code.
//! - A trace function may not allocate, may not run user JS, and
//!   may not enter the same heap recursively. Ordinary tracing
//!   must visit every strong [`crate::compressed::RawGc`] / `Gc<T>`
//!   slot. Ephemeron tracing must expose weak keys separately from
//!   conditionally-strong values.
//! - Image relocation passes the page map to the typed wrapper. Its local
//!   visitor rewrites strong slots before ephemerons and never retains slots.
//! - Image restore retraces bodies after relocation unless their type declares
//!   that visiting the slots once completes all address updates.
//! - Remembered-parent tracing may restrict its walk to mutated slots, but
//!   must visit every young edge and retain slots whose targets remain young
//!   after the visitor returns. Full tracing never consumes that bookkeeping.
//!
//! # See also
//!
//! - GC architecture plan §2.3 (TraceTable row), §6.1 (unsafe
//!   boundary).

use crate::compressed::RawGc;
use crate::header::GcHeader;
use std::any::TypeId;

/// Visitor passed into a [`TraceFn`]. The argument is a pointer
/// to a slot holding a compressed offset; the GC may read the
/// offset, mark/copy the referenced object, and rewrite the slot
/// in place when the scavenger relocates an object.
pub type SlotVisitor<'a> = dyn FnMut(*mut RawGc) + 'a;

/// Exclusive, synchronous access to strong fields of one GC body.
///
/// The collector selects the operation. Implementations lend handles, never
/// slot addresses. Null handles are skipped. The borrow of a field ends on
/// return, including when a moving pass updates it.
///
/// ```compile_fail,E0308
/// use otter_gc::{BodyTracer, Gc};
/// fn shared(trace: &mut BodyTracer<'_>, field: &Gc<()>) {
///     trace.handle(field);
/// }
/// ```
///
/// ```compile_fail,E0308
/// use otter_gc::{BodyTracer, Gc};
/// fn raw(trace: &mut BodyTracer<'_>, pointer: *mut Gc<()>) {
///     trace.handle(pointer);
/// }
/// ```
pub struct BodyTracer<'a> {
    visit: &'a mut SlotVisitor<'a>,
}

impl BodyTracer<'_> {
    /// Visit the actual compressed field, preserving its payload type.
    #[inline]
    pub fn handle<T: ?Sized>(&mut self, field: &mut crate::Gc<T>) {
        if !field.is_null() {
            (self.visit)(std::ptr::from_mut(field).cast());
        }
    }

    /// Visit the compressed portion of a tagged or type-erased field.
    ///
    /// # Safety
    /// The word must hold a valid GC edge for this pass, not an immediate
    /// or an arbitrary integer. The caller must maintain any enclosing tag.
    #[inline]
    pub unsafe fn compressed(&mut self, field: &mut RawGc) {
        (self.visit)(field);
    }
}

/// Bind a collector-owned slot operation for the duration of a body walk.
/// The callback must consume each field synchronously.
#[doc(hidden)]
#[inline]
pub fn body_tracer<'a>(visit: &'a mut SlotVisitor<'_>) -> BodyTracer<'a> {
    BodyTracer { visit }
}

/// Read-only concurrent marking consumes one already classified offset.
pub type ConcurrentSlotVisitor<'a> = dyn FnMut(RawGc) + 'a;

/// Load a live compressed handle once for concurrent marking.
///
/// # Safety
/// The slot is live, aligned and can only contain a handle or zero while
/// the marker runs. A tagged value needs a snapshot of its full word.
#[inline]
pub unsafe fn load_concurrent_slot(slot: *const RawGc) -> RawGc {
    use std::sync::atomic::{AtomicU32, Ordering};
    // SAFETY: the caller owns the slot lifetime and storage layout.
    RawGc(unsafe { AtomicU32::from_ptr(slot.cast_mut().cast()) }.load(Ordering::Relaxed))
}

/// Lend each conditional edge for one callback. Tagged representations
/// may lend a temporary offset and write it back when the callback returns.
pub type EphemeronValueVisitor<'a> = dyn FnMut(&mut dyn FnMut(&mut RawGc)) + 'a;

/// Weak keys and conditional edges are exclusive while workers are idle.
/// Each borrow ends with its callback. A collector may visit values only for
/// live keys, while image relocation must rewrite every edge.
///
/// ```compile_fail,E0521
/// use otter_gc::{raw::RawGc, trace::EphemeronVisitor};
/// let mut saved: Option<&mut RawGc> = None;
/// let visit: &mut EphemeronVisitor<'_> = &mut |key, _| saved = Some(key);
/// ```
pub type EphemeronVisitor<'a> = dyn FnMut(&mut RawGc, &mut EphemeronValueVisitor<'_>) + 'a;

/// Function-pointer signature for `type_tag → trace` table
/// entries. The function reads the object's slots and yields
/// `*mut RawGc` to the visitor, one per child reference.
///
/// # Safety
///
/// Implementations require `header` to be a valid pointer to a
/// `GcHeader` whose payload is a `T` for which `T::TYPE_TAG`
/// matches `(*header).type_tag()`. The wrapper [`TraceTable::register`]
/// enforces this invariant by storing only generated wrappers
/// keyed by the registering type.
pub type TraceFn = unsafe fn(header: *mut GcHeader, visitor: &mut SlotVisitor<'_>);

/// Function-pointer signature of a concurrent-marking visit: `false` when the
/// body's current layout cannot be read beside the mutator, and the final
/// pause must visit it instead.
pub type ConcurrentTraceFn =
    unsafe fn(header: *mut GcHeader, visitor: &mut ConcurrentSlotVisitor<'_>) -> bool;

/// Function-pointer signature for type-specific ephemeron tracing.
pub type EphemeronTraceFn = unsafe fn(header: *mut GcHeader, visitor: &mut EphemeronVisitor<'_>);

/// Trait every heap-allocated type implements so the GC knows how
/// to (a) tag its allocations and (b) walk its outgoing
/// references.
///
/// Implementations are registered with the GC through
/// [`crate::heap::GcHeap::register_traceable`], which wires
/// `T::TRACE_FN` into a [`TraceTable`] slot keyed by
/// `T::TYPE_TAG`.
///
/// **Downstream crates that keep `forbid(unsafe_code)`** (every
/// `crates/*` crate except `otter-gc` itself) cannot impl
/// this trait directly — `trace_slots` is `unsafe fn`. Such
/// crates impl [`SafeTraceable`] instead; a blanket impl below
/// lifts that into a `Traceable`.
pub trait Traceable: 'static {
    /// Unique 8-bit type tag — the table index. Implementations
    /// must coordinate to avoid collisions.
    const TYPE_TAG: u8;

    /// What this body keeps in its first word; see [`crate::cell_map`].
    const MAP_WORD: crate::cell_map::MapWord = crate::cell_map::MapWord::Internal;

    /// Set only for bodies whose trace updates slots without deriving any
    /// state from other bodies. By default restore repeats the trace after
    /// all strong and weak edges in the image have reached their final homes.
    const IMAGE_TRACE_ONCE: bool = false;

    /// Walk every outgoing GC reference held by `self`, yielding
    /// the slot's address (`*mut RawGc`) to the visitor.
    ///
    /// # Safety
    ///
    /// `this` must be a valid pointer to a fully-constructed
    /// `Self` allocated by the GC. The implementation must:
    /// - not allocate inside the heap,
    /// - not retain references to the visitor,
    /// - not read past the object's payload.
    unsafe fn trace_slots(this: *mut Self, visitor: &mut SlotVisitor<'_>);

    /// Optional strong-slot walk for whole-image relocation. An owner may
    /// omit duplicate visits to slots in another body traced by the image.
    /// The default uses ordinary tracing.
    const IMAGE_SLOTS: Option<fn(&mut Self, &mut BodyTracer<'_>)> = None;

    /// Walk the young edges of an old object recorded by the write barrier.
    ///
    /// The default walks every strong slot. Bodies with precise mutation
    /// bookkeeping may restrict this walk, provided every old-to-young edge
    /// is visited. A visitor can leave a target young when another root has
    /// already copied it into to-space; such slots must remain dirty for the
    /// next collection. This hook is never used for full marking, young-body
    /// Cheney scans, or snapshot relocation.
    ///
    /// # Safety
    ///
    /// Same payload-validity and no-allocation contract as [`Self::trace_slots`].
    unsafe fn trace_remembered_slots(this: *mut Self, visitor: &mut SlotVisitor<'_>) {
        // SAFETY: the caller supplies the same valid payload as ordinary tracing.
        unsafe { Self::trace_slots(this, visitor) }
    }

    /// Walk the outgoing references of a *pending* payload: the
    /// stack-resident value an allocation is about to copy into the
    /// heap, which a cap-triggered collection may have to see before
    /// the cell it will live in exists.
    ///
    /// This differs from [`Self::trace_slots`] for a body that carries
    /// a trailing array. That storage is part of the heap cell, not of
    /// `Self`, so a body whose trace walks it through a stored count
    /// must not walk it here: past the fixed part lies the caller's
    /// stack, and handing those words to the collector as slots hands
    /// it garbage. Such bodies override this to trace only their fixed
    /// part — and if that part is all count, to trace nothing.
    ///
    /// # Safety
    ///
    /// `this` must reference a fully-constructed `Self`, which unlike
    /// [`Self::trace_slots`] need not be in the heap. The same
    /// no-allocate, no-retain, no-read-past-the-payload rules apply,
    /// where "the payload" is `size_of::<Self>()` bytes.
    unsafe fn trace_pending_slots(this: *mut Self, visitor: &mut SlotVisitor<'_>) {
        // SAFETY: the caller upholds the contract above, which is the
        // `trace_slots` contract minus the in-heap requirement.
        unsafe { Self::trace_slots(this, visitor) }
    }

    /// Walk weak ephemeron entries. The default is no ephemeron
    /// edges. Collectors must not treat keys as ordinary strong
    /// slots; values become strong only when the key has already
    /// survived through another path.
    ///
    /// # Safety
    ///
    /// Same payload-validity contract as [`Self::trace_slots`].
    unsafe fn trace_ephemeron_slots(_this: *mut Self, _visitor: &mut EphemeronVisitor<'_>) {}

    /// Whether the concurrent marker may visit an old body of this type
    /// through [`Self::trace_concurrent`] while the mutator runs. A body that
    /// does not opt in is visited in the final marking pause instead.
    const CONCURRENT_MARKING: bool = false;

    /// Whether the mutator rewrites pointer words of an old body of this type
    /// in place: the concurrent marker then visits it under the cell's layout
    /// lock ([`crate::header::GcHeader::lock_layout`]), which such a rewrite
    /// takes while marking runs.
    const LAYOUT_LOCKED: bool = false;

    /// Snapshot the strong edges of an old body while the mutator runs.
    /// The offset and its type must come from the same read of a tagged
    /// word. Concurrent marking neither relocates nor rewrites a slot.
    /// A pointer installed after a visit is covered by the write barrier.
    /// Return false to have the final pause visit the body instead.
    ///
    /// # Safety
    /// Same payload-validity contract as [`Self::trace_slots`]; the body is
    /// old and marking is active. The callback may not create a reference
    /// to storage the mutator can change or use the moving visitor.
    unsafe fn trace_concurrent(
        _this: *const Self,
        _visitor: &mut ConcurrentSlotVisitor<'_>,
    ) -> bool {
        false
    }
}

/// Reclamation-time finalizer hook for GC bodies.
///
/// The collector invokes [`Self::finalize_safe`] once on every dead body during
/// nursery reclamation or the full-GC sweep, **before** the body's `Drop` impl
/// runs and before its storage is reclaimed.
///
/// Most heap-allocated bodies do not need a finalizer — Rust's
/// `Drop` is enough to release per-field resources. Bodies impl
/// `SafeFinalize` only when they own GC-ordered cleanup work that
/// must observe the post-mark live set (host registry pruning,
/// external counter decrements, fast-flag teardown, …).
///
/// Bodies typically derive `SafeFinalize` through
/// `#[derive(Groom)]` in `otter-macros`; the derive emits a
/// finalizer that walks each non-skipped field through
/// `GroomField::groom`.
///
/// Bodies that opt in must register themselves with the heap via
/// [`crate::heap::GcHeap::register_finalize`] (typically through
/// the helper emitted alongside the derive). Unregistered bodies
/// skip the finalize step entirely — the sweep dispatch only fires
/// when the type-tag slot is populated.
/// Signature of a sweep-time host-ref release wrapper.
pub type HostReleaseFn = unsafe fn(*mut GcHeader, &mut crate::host_refs::HostRefTable);

/// Signature of a restore-time foreign-ownership sever wrapper.
pub type SeverRestoredFn = unsafe fn(*mut GcHeader);

/// Sweep-time hook for bodies that name entries in the isolate's
/// [`crate::host_refs::HostRefTable`]. A finalizer cannot release the
/// slot — it runs against the body alone, with no heap in reach — so
/// the sweep invokes this with the table before finalize and drop.
pub trait ReleaseHostRefs: SafeTraceable {
    /// Release every host-ref index this body holds.
    fn release_host_refs(&mut self, table: &mut crate::host_refs::HostRefTable);
}

/// Restore-time hook for bodies that own storage outside the heap.
/// A restored page carries the source isolate's malloc pointers and vtables
/// verbatim. Even in the same process, the copied body would become a second
/// owner, so dereferencing or dropping those fields is unsound. The restore
/// invokes this on every such body BEFORE its first trace; the implementation
/// must overwrite the foreign fields (`std::ptr::write` — no drop, no read
/// through the old values) with independently owned state.
pub trait SeverRestoredPayload: SafeTraceable {
    /// Replace every foreign-owned field with process-local state.
    fn sever_restored_payload(&mut self);
}

pub trait SafeFinalize: SafeTraceable {
    /// Called by the sweeper on a dead body before
    /// `core::ptr::drop_in_place` runs. Must not allocate inside
    /// the GC heap, must not run user JavaScript, and must not
    /// re-enter the same heap.
    fn finalize_safe(&mut self);
}

/// Typed counterpart of [`Traceable`] for ordinary GC-managed types.
///
/// Strong fields are lent to [`BodyTracer`] for the duration of a visit.
/// Implementations must enumerate all live fields, not copies of handles.
///
/// The blanket impl below converts every `SafeTraceable` into a
/// `Traceable`, so types only need to spell one trait. The
/// unsafe-fn body lives entirely in this crate.
pub trait SafeTraceable: 'static {
    /// Unique 8-bit type tag — the table index. Implementations
    /// must coordinate to avoid collisions.
    const TYPE_TAG: u8;

    /// What this body keeps in its first word; see [`crate::cell_map`].
    const MAP_WORD: crate::cell_map::MapWord = crate::cell_map::MapWord::Internal;

    /// Set only for bodies whose trace updates slots without deriving any
    /// state from other bodies. By default restore repeats the trace after
    /// all strong and weak edges in the image have reached their final homes.
    const IMAGE_TRACE_ONCE: bool = false;

    /// Lend every outgoing strong handle to the collector. Do not allocate
    /// or retain the tracer. Tagged and aggregate fields use their own
    /// typed field walks.
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>);

    /// See [`Traceable::IMAGE_SLOTS`]. Every slot stored in this body must
    /// still be relocated, including handles to separate backing stores.
    const IMAGE_SLOTS: Option<fn(&mut Self, &mut BodyTracer<'_>)> = None;

    /// Safe counterpart to [`Traceable::trace_remembered_slots`]. The default
    /// visits every strong slot; specialized bodies must preserve every young
    /// edge, including targets left young by the visitor.
    fn trace_remembered_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        self.trace_slots_safe(visitor);
    }

    /// Safe counterpart to [`Traceable::trace_pending_slots`]: what to
    /// trace when `self` is still the allocation's stack-resident
    /// payload and its trailing storage does not exist yet.
    ///
    /// A body with no trailing array keeps this default. A body that
    /// traces a trailing array must override it, or the collector walks
    /// the stack past the payload.
    fn trace_pending_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        self.trace_slots_safe(visitor);
    }

    /// Safe counterpart to [`Traceable::trace_ephemeron_slots`].
    /// Most heap objects are not ephemeron tables and keep this
    /// no-op implementation.
    fn trace_ephemeron_slots_safe(&mut self, _visitor: &mut EphemeronVisitor<'_>) {}

    /// Safe counterpart to [`Traceable::CONCURRENT_MARKING`].
    const CONCURRENT_MARKING: bool = false;

    /// Safe counterpart to [`Traceable::LAYOUT_LOCKED`].
    const LAYOUT_LOCKED: bool = false;

    /// Explicit snapshot for types that opt in to concurrent marking.
    ///
    /// # Safety
    /// The live payload and concurrent-read contract of
    /// [`Traceable::trace_concurrent`] apply here.
    unsafe fn trace_concurrent_snapshot(
        _this: *const Self,
        _visitor: &mut ConcurrentSlotVisitor<'_>,
    ) -> bool {
        false
    }
}

impl<T: SafeTraceable> Traceable for T {
    const TYPE_TAG: u8 = <Self as SafeTraceable>::TYPE_TAG;
    const IMAGE_SLOTS: Option<fn(&mut Self, &mut BodyTracer<'_>)> =
        <Self as SafeTraceable>::IMAGE_SLOTS;
    const IMAGE_TRACE_ONCE: bool = <Self as SafeTraceable>::IMAGE_TRACE_ONCE;
    const MAP_WORD: crate::cell_map::MapWord = <Self as SafeTraceable>::MAP_WORD;

    /// Bridge from the safe trait to the unsafe-fn `Traceable`.
    ///
    /// # Safety
    ///
    /// Inherits the [`Traceable::trace_slots`] contract — the
    /// caller (the GC's mark / scavenge dispatch) upholds it.
    unsafe fn trace_slots(this: *mut Self, visitor: &mut SlotVisitor<'_>) {
        // SAFETY: per the Traceable contract, `this` references
        // a fully-constructed `Self`; we re-borrow as `&mut Self`
        // for the duration of the safe call.
        unsafe {
            (*this).trace_slots_safe(&mut body_tracer(visitor));
        }
    }

    unsafe fn trace_pending_slots(this: *mut Self, visitor: &mut SlotVisitor<'_>) {
        // SAFETY: same bridge contract as `trace_slots`, minus the
        // in-heap requirement.
        unsafe {
            (*this).trace_pending_slots_safe(&mut body_tracer(visitor));
        }
    }

    unsafe fn trace_ephemeron_slots(this: *mut Self, visitor: &mut EphemeronVisitor<'_>) {
        // SAFETY: same bridge contract as `trace_slots`.
        unsafe {
            (*this).trace_ephemeron_slots_safe(visitor);
        }
    }

    unsafe fn trace_remembered_slots(this: *mut Self, visitor: &mut SlotVisitor<'_>) {
        // SAFETY: same payload-validity contract as `trace_slots`.
        unsafe { (*this).trace_remembered_slots_safe(&mut body_tracer(visitor)) }
    }

    const CONCURRENT_MARKING: bool = <Self as SafeTraceable>::CONCURRENT_MARKING;
    const LAYOUT_LOCKED: bool = <Self as SafeTraceable>::LAYOUT_LOCKED;

    unsafe fn trace_concurrent(this: *const Self, visitor: &mut ConcurrentSlotVisitor<'_>) -> bool {
        // SAFETY: inherits the concurrent snapshot contract.
        unsafe { Self::trace_concurrent_snapshot(this, visitor) }
    }
}

/// Identical payload contract to [`TraceFn`]. Only the image walk passes
/// the relocation map, allowing each typed wrapper to inline slot updates.
type ImageTraceFn = unsafe fn(*mut GcHeader, &crate::Relocation);

/// A 256-entry array of [`TraceFn`] pointers, indexed by
/// [`GcHeader::type_tag`]. Empty slots stay `None`.
#[derive(Clone)]
pub struct TraceTable {
    table: [Option<TraceFn>; 256],
    // Unit cannot be a payload (zero-sized), so it marks unused tags.
    types: [TypeId; 256],
    remembered_table: [Option<TraceFn>; 256],
    /// Concurrent-marking visits of the types that opted in, with whether
    /// each takes the cell's layout lock.
    concurrent_table: [Option<(ConcurrentTraceFn, bool)>; 256],
    ephemeron_table: [Option<EphemeronTraceFn>; 256],
    /// Drop functions used by the sweeper to invoke `T`'s `Drop`
    /// on dead objects (so e.g. boxed strings get their backing
    /// freed). `None` for plain-old-data types.
    drop_table: [Option<unsafe fn(*mut GcHeader)>; 256],
    /// Sweep-time host-ref release hooks, `None` for every other tag.
    /// Fires before `finalize_table`.
    host_release_table: [Option<HostReleaseFn>; 256],
    /// Whether a tag has any of the drop, finalize or host-release hooks.
    cleanup_table: [bool; 256],
    sever_restored_table: [Option<SeverRestoredFn>; 256],
    image_trace_once: [bool; 256],
    image_trace: [Option<ImageTraceFn>; 256],
    /// Sweep-time finalizers for bodies that impl [`SafeFinalize`].
    /// `None` for every other tag. Fires *before* `drop_table`.
    finalize_table: [Option<unsafe fn(*mut GcHeader)>; 256],
    /// Rust type name behind each tag, captured at registration.
    /// Diagnostics only — [`crate::census`] renders it so a heap
    /// table reads as type names rather than bare tag bytes.
    name_table: [Option<&'static str>; 256],
    /// Each registered tag's [`Traceable::MAP_WORD`] declaration.
    map_word_table: [crate::cell_map::MapWord; 256],
}

impl Default for TraceTable {
    fn default() -> Self {
        Self::new()
    }
}

impl TraceTable {
    /// Construct an empty table.
    pub const fn new() -> Self {
        Self {
            table: [None; 256],
            types: [TypeId::of::<()>(); 256],
            remembered_table: [None; 256],
            concurrent_table: [None; 256],
            ephemeron_table: [None; 256],
            drop_table: [None; 256],
            finalize_table: [None; 256],
            host_release_table: [None; 256],
            cleanup_table: [false; 256],
            sever_restored_table: [None; 256],
            image_trace_once: [false; 256],
            image_trace: [None; 256],
            name_table: [None; 256],
            map_word_table: [crate::cell_map::MapWord::Internal; 256],
        }
    }

    #[inline]
    pub(crate) fn registered_as<T: Traceable>(&self) -> bool {
        self.types[T::TYPE_TAG as usize] == TypeId::of::<T>()
    }

    /// Register a [`Traceable`] implementation. The wrapper
    /// `trace_wrapper` casts the raw header pointer to `*mut T`
    /// (skipping the header) and forwards to `T::trace_slots`.
    pub fn register<T: Traceable>(&mut self) {
        const {
            // A scavenge stores the forwarding offset in the first four
            // payload bytes. A zero-sized payload makes a header-only cell,
            // so that write would land on the next object's header; any
            // non-empty payload rounds the cell up to CELL_SIZE bytes of room.
            assert!(
                std::mem::size_of::<T>() != 0,
                "GC payloads need room for the scavenger's forwarding offset"
            );
        }
        assert!(
            T::TYPE_TAG != crate::header::FREE_TAG,
            "FREE_TAG is reserved for free-space fillers"
        );
        unsafe fn trace_wrapper<T: Traceable>(
            header: *mut GcHeader,
            visitor: &mut SlotVisitor<'_>,
        ) {
            // SAFETY: by the [`Traceable`] safety contract,
            // `header` precedes a valid `T` payload.
            unsafe {
                let payload = (header as *mut u8)
                    .add(std::mem::size_of::<GcHeader>())
                    .cast::<T>();
                T::trace_slots(payload, visitor);
            }
        }
        unsafe fn drop_wrapper<T: Traceable>(header: *mut GcHeader) {
            // SAFETY: header precedes a valid T payload.
            unsafe {
                let payload = (header as *mut u8)
                    .add(std::mem::size_of::<GcHeader>())
                    .cast::<T>();
                core::ptr::drop_in_place(payload);
            }
        }
        unsafe fn remembered_wrapper<T: Traceable>(
            header: *mut GcHeader,
            visitor: &mut SlotVisitor<'_>,
        ) {
            // SAFETY: the registered header precedes a valid T payload.
            unsafe {
                let payload = header
                    .cast::<u8>()
                    .add(std::mem::size_of::<GcHeader>())
                    .cast::<T>();
                T::trace_remembered_slots(payload, visitor);
            }
        }
        unsafe fn concurrent_wrapper<T: Traceable>(
            header: *mut GcHeader,
            visitor: &mut ConcurrentSlotVisitor<'_>,
        ) -> bool {
            // SAFETY: the registered header precedes a valid T payload.
            unsafe {
                let payload = header
                    .cast::<u8>()
                    .add(std::mem::size_of::<GcHeader>())
                    .cast::<T>();
                T::trace_concurrent(payload, visitor)
            }
        }
        unsafe fn ephemeron_wrapper<T: Traceable>(
            header: *mut GcHeader,
            visitor: &mut EphemeronVisitor<'_>,
        ) {
            // SAFETY: by the [`Traceable`] safety contract,
            // `header` precedes a valid `T` payload.
            unsafe {
                let payload = (header as *mut u8)
                    .add(std::mem::size_of::<GcHeader>())
                    .cast::<T>();
                T::trace_ephemeron_slots(payload, visitor);
            }
        }
        // Unlike marking, relocation must update *all* ephemeron edges.
        // A single typed dispatch lets types without weak entries compile
        // away the second visit. Strong slots must move before following
        // backing-store handles to their weak entries.
        unsafe fn image_wrapper<T: Traceable>(
            header: *mut GcHeader,
            relocation: &crate::Relocation,
        ) {
            // SAFETY: both wrappers operate on this same live T and expose
            // writable slots only for the duration of the visitor. A shared
            // slot already rewritten into a destination page is left alone.
            unsafe {
                let mut relocate = |slot: &mut RawGc| {
                    if let Some(offset) = relocation.relocate(slot.0) {
                        *slot = RawGc(offset);
                    }
                };
                // Strong tracers may supply the low word of a tagged value.
                // Keep that raw access separate from exclusive weak borrows.
                let mut visit = |slot: *mut RawGc| {
                    if let Some(offset) = relocation.relocate((*slot).0) {
                        *slot = RawGc(offset);
                    }
                };
                if let Some(trace) = T::IMAGE_SLOTS {
                    // As in trace_wrapper, registration guarantees that the
                    // header precedes a fully initialized, exclusive T.
                    let payload = header.cast::<u8>().add(size_of::<GcHeader>()).cast::<T>();
                    trace(&mut *payload, &mut body_tracer(&mut visit));
                } else {
                    trace_wrapper::<T>(header, &mut visit);
                }
                ephemeron_wrapper::<T>(header, &mut |key, values| {
                    relocate(key);
                    values(&mut relocate);
                });
            }
        }
        let tag = T::TYPE_TAG as usize;
        if self.table[tag].is_some() {
            assert!(
                self.registered_as::<T>(),
                "trace tag {tag} already registered with a different type"
            );
            return;
        }
        self.types[tag] = TypeId::of::<T>();
        self.table[tag] = Some(trace_wrapper::<T>);
        self.image_trace_once[tag] = T::IMAGE_TRACE_ONCE;
        self.image_trace[tag] = Some(image_wrapper::<T>);
        self.remembered_table[tag] = Some(remembered_wrapper::<T>);
        self.concurrent_table[tag] =
            T::CONCURRENT_MARKING.then_some((concurrent_wrapper::<T>, T::LAYOUT_LOCKED));
        self.ephemeron_table[tag] = Some(ephemeron_wrapper::<T>);
        self.name_table[tag] = Some(std::any::type_name::<T>());
        self.map_word_table[tag] = T::MAP_WORD;
        // Only set drop if needed — saves one indirect call per
        // dead object on plain-old-data types.
        if std::mem::needs_drop::<T>() {
            self.drop_table[tag] = Some(drop_wrapper::<T>);
            self.cleanup_table[tag] = true;
        }
    }

    pub(crate) fn image_trace(&self, tag: u8) -> Option<ImageTraceFn> {
        self.image_trace[tag as usize]
    }

    pub(crate) fn needs_image_retrace(&self, tag: u8) -> bool {
        !self.image_trace_once[tag as usize]
    }

    /// Whether a dead body of `tag` has a reclamation hook — drop, finalize
    /// or host release — so the young generation must track it.
    #[inline]
    #[must_use]
    pub fn needs_cleanup(&self, tag: u8) -> bool {
        self.cleanup_table[tag as usize]
    }

    /// Host references drop with the table. Only these hooks run per body
    /// when disposing of the entire heap.
    pub(crate) fn needs_disposal(&self, tag: u8) -> bool {
        self.get_drop(tag).is_some() || self.get_finalize(tag).is_some()
    }

    /// What a cell of `tag` keeps in its first body word;
    /// [`crate::cell_map::MapWord::Internal`] for an unregistered tag.
    #[inline]
    #[must_use]
    pub fn map_word(&self, tag: u8) -> crate::cell_map::MapWord {
        self.map_word_table[tag as usize]
    }

    /// Look up the trace function for a given type tag.
    #[inline]
    pub fn get(&self, tag: u8) -> Option<TraceFn> {
        self.table[tag as usize]
    }

    /// The concurrent-marking visit of every registered type and whether it
    /// takes the layout lock, `None` for a type the final pause visits.
    #[must_use]
    pub(crate) fn concurrent_entries(&self) -> [Option<(ConcurrentTraceFn, bool)>; 256] {
        self.concurrent_table
    }

    /// Rust type name registered under `tag`, or `None` when no
    /// type has been registered there yet.
    #[inline]
    #[must_use]
    pub fn name(&self, tag: u8) -> Option<&'static str> {
        self.name_table[tag as usize]
    }

    /// Whether a header could belong to a live body of a registered
    /// type.
    ///
    /// The debug verifiers use this to decide whether a slot holds a real
    /// reference or a stale word, so it must reject garbage without ever
    /// rejecting a body the heap can actually produce. The load-bearing
    /// test is the type tag: every allocated body registers one, and an
    /// arbitrary byte pattern almost never lands on a registered tag.
    ///
    /// Size is only checked for the two things it cannot be — zero, or
    /// running past the end of the cage. It deliberately carries no
    /// upper bound beyond that: a large-object region is sized to its
    /// body, so a string that owns its code units is legitimately
    /// megabytes long, and a fixed ceiling here would report every one of
    /// them as corruption.
    #[inline]
    #[must_use]
    pub fn header_could_be_live(&self, offset: u32, size_bytes: u32, type_tag: u8) -> bool {
        if size_bytes == 0 || self.get(type_tag).is_none() {
            return false;
        }
        u64::from(offset) + u64::from(size_bytes) <= crate::compressed::cage_size() as u64
    }

    /// Whether the type registered under `tag` needs dropping.
    ///
    /// A GC body needs dropping exactly when it owns something the heap
    /// does not — a `Vec`, a `Box`, an `Arc`, a hash table. That makes
    /// this the completeness check the slot walk cannot do: a field with
    /// no GC handles in it still holds a buffer an opaque page image cannot
    /// duplicate without a sever/rebuild contract.
    #[inline]
    #[must_use]
    pub fn owns_outside_storage(&self, tag: u8) -> bool {
        self.drop_table[tag as usize].is_some()
    }

    /// Look up the drop function for a given type tag.
    #[inline]
    pub fn get_drop(&self, tag: u8) -> Option<unsafe fn(*mut GcHeader)> {
        self.drop_table[tag as usize]
    }

    /// Look up the finalize function for a given type tag.
    /// `None` when the tag has no [`SafeFinalize`] registration.
    #[inline]
    pub fn get_finalize(&self, tag: u8) -> Option<unsafe fn(*mut GcHeader)> {
        self.finalize_table[tag as usize]
    }

    /// Look up the host-ref release function for a given type tag.
    /// `None` when the tag has no [`ReleaseHostRefs`] registration.
    #[inline]
    pub fn get_host_release(&self, tag: u8) -> Option<HostReleaseFn> {
        self.host_release_table[tag as usize]
    }

    /// Register the host-ref release wrapper for a type that opts into
    /// [`ReleaseHostRefs`]. Also registers the payload type.
    pub fn register_host_release<T: Traceable + ReleaseHostRefs>(&mut self) {
        unsafe fn release_wrapper<T: Traceable + ReleaseHostRefs>(
            header: *mut GcHeader,
            table: &mut crate::host_refs::HostRefTable,
        ) {
            // SAFETY: by the [`Traceable`] safety contract,
            // `header` precedes a valid `T` payload.
            unsafe {
                let payload = (header as *mut u8)
                    .add(std::mem::size_of::<GcHeader>())
                    .cast::<T>();
                (*payload).release_host_refs(table);
            }
        }
        let tag = <T as Traceable>::TYPE_TAG as usize;
        self.register::<T>();
        self.host_release_table[tag] = Some(release_wrapper::<T>);
        self.cleanup_table[tag] = true;
    }

    /// Look up the restore-time sever function for a type tag. `None`
    /// when the tag has no [`SeverRestoredPayload`] registration.
    #[inline]
    pub fn get_sever_restored(&self, tag: u8) -> Option<SeverRestoredFn> {
        self.sever_restored_table[tag as usize]
    }

    /// Register the restore-time sever wrapper for a type that opts
    /// into [`SeverRestoredPayload`]. Also registers the payload type.
    pub fn register_sever_restored<T: Traceable + SeverRestoredPayload>(&mut self) {
        unsafe fn sever_wrapper<T: Traceable + SeverRestoredPayload>(header: *mut GcHeader) {
            // SAFETY: by the [`Traceable`] safety contract, `header`
            // precedes a valid `T` payload.
            unsafe {
                let payload = (header as *mut u8)
                    .add(std::mem::size_of::<GcHeader>())
                    .cast::<T>();
                (*payload).sever_restored_payload();
            }
        }
        let tag = <T as Traceable>::TYPE_TAG as usize;
        self.register::<T>();
        self.sever_restored_table[tag] = Some(sever_wrapper::<T>);
    }

    /// Register the finalize wrapper for a type that opts into
    /// [`SafeFinalize`]. Also registers the payload type.
    pub fn register_finalize<T: Traceable + SafeFinalize>(&mut self) {
        unsafe fn finalize_wrapper<T: Traceable + SafeFinalize>(header: *mut GcHeader) {
            // SAFETY: by the [`Traceable`] safety contract,
            // `header` precedes a valid `T` payload.
            unsafe {
                let payload = (header as *mut u8)
                    .add(std::mem::size_of::<GcHeader>())
                    .cast::<T>();
                (*payload).finalize_safe();
            }
        }
        let tag = <T as Traceable>::TYPE_TAG as usize;
        self.register::<T>();
        self.finalize_table[tag] = Some(finalize_wrapper::<T>);
        self.cleanup_table[tag] = true;
    }

    /// Invoke the trace function for `header`, if registered.
    ///
    /// # Safety
    ///
    /// `header` must point to a valid `GcHeader` whose type tag
    /// matches a registered entry; the same contract as
    /// [`Traceable::trace_slots`].
    #[inline]
    pub unsafe fn trace(&self, header: *mut GcHeader, visitor: &mut SlotVisitor<'_>) {
        // SAFETY: precondition delegated to the caller.
        unsafe {
            let tag = (*header).type_tag();
            if let Some(f) = self.table[tag as usize] {
                f(header, visitor);
            }
        }
    }

    /// Invoke the remembered-parent trace function for `header`.
    ///
    /// # Safety
    ///
    /// Same payload-validity contract as [`Self::trace`]. The caller must be
    /// tracing an old remembered parent during a minor collection.
    #[inline]
    pub unsafe fn trace_remembered(&self, header: *mut GcHeader, visitor: &mut SlotVisitor<'_>) {
        // SAFETY: the caller upholds the registered payload contract.
        unsafe {
            if let Some(trace) = self.remembered_table[(*header).type_tag() as usize] {
                trace(header, visitor);
            }
        }
    }

    /// Invoke the ephemeron trace function for `header`, if registered.
    ///
    /// # Safety
    ///
    /// Same payload-validity contract as [`Self::trace`].
    #[inline]
    pub unsafe fn trace_ephemerons(
        &self,
        header: *mut GcHeader,
        visitor: &mut EphemeronVisitor<'_>,
    ) {
        // SAFETY: precondition delegated to the caller.
        unsafe {
            let tag = (*header).type_tag();
            if let Some(f) = self.ephemeron_table[tag as usize] {
                f(header, visitor);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compressed::Gc;

    struct Leaf(#[allow(dead_code)] u64);

    impl Traceable for Leaf {
        const TYPE_TAG: u8 = 0xA0;
        unsafe fn trace_slots(_this: *mut Self, _v: &mut SlotVisitor<'_>) {}
    }

    struct Node {
        next: Gc<Node>,
    }

    impl Traceable for Node {
        const TYPE_TAG: u8 = 0xA1;
        unsafe fn trace_slots(this: *mut Self, v: &mut SlotVisitor<'_>) {
            unsafe {
                let slot = core::ptr::addr_of_mut!((*this).next) as *mut RawGc;
                v(slot);
            }
        }
    }

    #[test]
    fn register_and_lookup() {
        let mut t = TraceTable::new();
        t.register::<Leaf>();
        t.register::<Node>();
        assert!(t.get(Leaf::TYPE_TAG).is_some());
        assert!(t.get(Node::TYPE_TAG).is_some());
        assert!(t.get(0).is_none());
    }
}
