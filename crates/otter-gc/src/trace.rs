//! Type-tag → trace function dispatch table.
//!
//! Tracing is the hot path of every GC cycle. Body dispatch is a
//! single indexed load + indirect call: the [`TraceTable`] is a
//! `[Option<TraceFn>; 256]` keyed by [`crate::header::GcHeader::type_tag`]
//! — no `Box<dyn>`, no `dyn Any`, no downcast.
//!
//! # Contents
//!
//! - `TraceFn` / `EphemeronTraceFn` — function-pointer
//!   signatures stored in the table.
//! - [`ConcurrentSnapshot`] — typed, pinned access for background readers.
//! - `TraceBody` — pinned header and payload access for registered hooks.
//! - [`BodyTracer`] — exclusive field borrows for [`SafeTraceable`] bodies.
//! - Stopped marking shades copied edges directly into the local worklist.
//!   Inspection receives copies. Evacuation borrows the
//!   actual fields. Concurrent marking uses explicit atomic snapshots.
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

mod cell;
use crate::compressed::RawGc;
pub(crate) use cell::{Gray, TraceBody, TraceCage, TraceCell};
use std::any::TypeId;

use std::sync::atomic::{AtomicU32, Ordering};

/// Only collector code can access a writable word. Parallel workers can
/// encounter the same edge, so evacuation uses atomic loads and stores.
/// The lifetime is tied to the owner even for the low word of a tagged cell.
pub(crate) struct RelocationSlot<'a>(&'a AtomicU32);

impl<'a> RelocationSlot<'a> {
    #[inline]
    pub(crate) fn compressed(cell: &'a std::cell::Cell<RawGc>) -> Self {
        // SAFETY: RawGc is transparent over u32. The cell is writable
        // throughout this stopped borrow, with no concurrent mutator.
        Self(unsafe { AtomicU32::from_ptr(cell.as_ptr().cast()) })
    }

    #[inline]
    fn handle<T: ?Sized>(field: &'a mut crate::Gc<T>) -> Self {
        // SAFETY: Gc<T> is a transparent aligned offset borrowed exclusively.
        Self(unsafe { AtomicU32::from_ptr(std::ptr::from_mut(field).cast()) })
    }

    #[inline]
    pub(crate) fn address(&self) -> usize {
        self.0.as_ptr().addr()
    }

    #[inline]
    pub(crate) fn load(&self) -> RawGc {
        RawGc(self.0.load(Ordering::Relaxed))
    }

    #[inline]
    pub(crate) fn relocate(self, target: RawGc) {
        self.0.store(target.0, Ordering::Relaxed);
    }
}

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
    target: TraceTarget<'a>,
}

enum TraceTarget<'a> {
    Mark(TraceCage, &'a mut Vec<Gray>),
    Edges(&'a mut dyn FnMut(RawGc)),
    Slots(&'a mut dyn FnMut(RelocationSlot<'_>)),
}

impl<'a> BodyTracer<'a> {
    /// # Safety
    /// Only use with stopped, registered bodies of this heap. Every non-null
    /// edge must name an initialized cell pinned through the drain.
    #[inline]
    pub(crate) unsafe fn marking(cage: TraceCage, local: &'a mut Vec<Gray>) -> Self {
        Self {
            target: TraceTarget::Mark(cage, local),
        }
    }

    /// Visit the actual compressed field, preserving its payload type.
    #[inline]
    pub fn handle<T: ?Sized>(&mut self, field: &mut crate::Gc<T>) {
        if !field.is_null() {
            self.visit(field.raw(), || RelocationSlot::handle(field));
        }
    }

    #[inline]
    fn visit<'s>(&mut self, edge: RawGc, slot: impl FnOnce() -> RelocationSlot<'s>) {
        match &mut self.target {
            TraceTarget::Mark(cage, local) => {
                // SAFETY: marking binds the tracer to a stopped walk of pinned edges.
                if let Some(gray) = unsafe { cage.shade(edge, false) } {
                    local.push(gray);
                }
            }
            TraceTarget::Edges(visit) => visit(edge),
            TraceTarget::Slots(visit) => visit(slot()),
        }
    }

    /// Trace a handle shared by a pending allocation and its initializer.
    /// The owner retains the cell and observes any relocation on return.
    #[inline]
    pub fn handle_cell<T: ?Sized>(&mut self, cell: &std::cell::Cell<crate::Gc<T>>) {
        let before = cell.get();
        let mut current = before;
        self.handle(&mut current);
        if before.offset() != current.offset() {
            cell.set(current);
        }
    }

    /// Visit the compressed portion of a tagged or type-erased field.
    ///
    /// # Safety
    /// The word must hold a valid GC edge for this pass, not an immediate
    /// or an arbitrary integer. The caller must maintain any enclosing tag.
    #[inline]
    pub(crate) unsafe fn compressed(&mut self, field: &mut RawGc) {
        self.visit(*field, || {
            RelocationSlot::compressed(std::cell::Cell::from_mut(field))
        });
    }

    /// Reuse a classified 64-bit word for observation. Only a slot walk
    /// needs the address of the embedded offset, never an exclusive Rust
    /// reference to half of a shared cell.
    ///
    /// # Safety
    /// `T` must be transparent over a u64. `bits` is the current cell word
    /// after any image rebase. Its low 32 bits must be a live compressed
    /// edge; replacing them with a forwarded offset must preserve the tag.
    #[inline]
    pub unsafe fn tagged_word<T>(&mut self, cell: &std::cell::Cell<T>, bits: u64) {
        const {
            assert!(size_of::<T>() == 8 && align_of::<T>() == 8);
            assert!(cfg!(target_endian = "little"));
        }
        self.visit(RawGc(bits as u32), || {
            // SAFETY: the classified, aligned low word is writable for
            // this call. The callback cannot retain its atomic borrow.
            RelocationSlot(unsafe { AtomicU32::from_ptr(cell.as_ptr().cast()) })
        });
    }
}

/// Bind a collector-owned slot operation for the duration of a body walk.
/// The callback must consume each field synchronously.
#[doc(hidden)]
#[inline]
pub(crate) fn body_tracer<'a>(visit: &'a mut dyn FnMut(RelocationSlot<'_>)) -> BodyTracer<'a> {
    BodyTracer {
        target: TraceTarget::Slots(visit),
    }
}

/// Run a body walk with a consumer that sees only copied edge words.
/// No caller can retain a field reference or use it for relocation.
#[inline]
pub fn observe_edges(walk: impl FnOnce(&mut BodyTracer<'_>), mut visit: impl FnMut(RawGc)) {
    walk(&mut BodyTracer {
        target: TraceTarget::Edges(&mut visit),
    });
}

/// A registered old payload pinned for one background visit. The mutator
/// may be writing fields, so this view never lends a shared reference to T.
/// A layout-locked type holds its lock for the entire borrow.
///
/// ```compile_fail
/// use otter_gc::trace::{ConcurrentSnapshot, SafeTraceable};
/// fn retain<T: SafeTraceable>(visit: ConcurrentSnapshot<'_, T>) -> ConcurrentSnapshot<'static, T> {
///     visit
/// }
/// ```
pub struct ConcurrentSnapshot<'a, T: ?Sized> {
    body: &'a TraceBody<'a>,
    // A reader for T cannot be substituted for one with a different layout.
    ty: std::marker::PhantomData<fn(*mut T)>,
}

impl<T: SafeTraceable> ConcurrentSnapshot<'_, T> {
    /// Initialized payload and trailing storage, excluding the GC header.
    #[inline]
    pub fn payload_size(&self) -> usize {
        self.body.header().payload_size() as usize
    }

    /// For engine readers of atomic fields and immutable storage only.
    /// The address is valid only during this snapshot and grants no
    /// permission to borrow or write the entire payload.
    #[inline]
    pub fn as_ptr(&self) -> *const T {
        self.body.snapshot_ptr::<T>()
    }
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
/// entries. The registered wrapper lends a typed body to the tracer.
///
/// # Safety
///
/// The dispatch table selects the registered payload type. Stopped traces
/// own the payload exclusively. Concurrent visits only read snapshots.
pub(crate) type TraceFn = unsafe fn(body: &mut TraceBody<'_>, visitor: &mut BodyTracer<'_>);

/// Function-pointer signature of a concurrent-marking visit: `false` when the
/// body's current layout cannot be read beside the mutator, and the final
/// pause must visit it instead.
pub(crate) type ConcurrentTraceFn =
    unsafe fn(body: &TraceBody<'_>, visitor: &mut ConcurrentSlotVisitor<'_>) -> bool;

/// Function-pointer signature for type-specific ephemeron tracing.
type EphemeronTraceFn = unsafe fn(body: &mut TraceBody<'_>, visitor: &mut EphemeronVisitor<'_>);

/// Signature of a sweep-time host-ref release wrapper.
type HostReleaseFn = unsafe fn(&mut TraceBody<'_>, &mut crate::host_refs::HostRefTable);

/// Signature of a restore-time foreign-ownership sever wrapper.
type SeverRestoredFn = unsafe fn(&mut TraceBody<'_>);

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
pub trait SafeFinalize: SafeTraceable {
    /// Called by the sweeper on a dead body before
    /// `core::ptr::drop_in_place` runs. Must not allocate inside
    /// the GC heap, must not run user JavaScript, and must not
    /// re-enter the same heap.
    fn finalize_safe(&mut self);
}

/// Single registration contract for GC-managed bodies.
///
/// Lend actual fields, not copies, to [`BodyTracer`]. Do not allocate,
/// retain the tracer, run JavaScript or reenter the heap. Registration
/// generates the erased table entries; ordinary bodies need no pointers.
///
/// The body borrow cannot escape the walk, even into another field.
///
/// ```compile_fail
/// use otter_gc::{BodyTracer, Gc, SafeTraceable};
/// struct Node {
///     child: Gc<Node>,
///     saved: Option<&'static mut Gc<Node>>,
/// }
/// impl SafeTraceable for Node {
///     const TYPE_TAG: u8 = 42;
///     fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
///         visitor.handle(&mut self.child);
///         self.saved = Some(&mut self.child);
///     }
/// }
/// ```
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

    /// Optional image-specific walk. Every slot stored in this body must
    /// still be relocated, including handles to separate backing stores.
    const IMAGE_SLOTS: Option<fn(&mut Self, &mut BodyTracer<'_>)> = None;

    /// Walk an old remembered parent during a minor GC. The default
    /// visits every strong slot; specialized bodies must preserve every young
    /// edge, including targets left young by the visitor.
    fn trace_remembered_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        self.trace_slots_safe(visitor);
    }

    /// Fields to trace while `self` is the stack-resident
    /// payload and its trailing storage does not exist yet.
    ///
    /// A body with no trailing array keeps this default. A body that
    /// traces a trailing array must override it, or the collector walks
    /// the stack past the payload.
    fn trace_pending_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        self.trace_slots_safe(visitor);
    }

    /// Lend weak keys separately from their conditional values.
    /// Most heap objects are not ephemeron tables and keep this
    /// no-op implementation.
    fn trace_ephemeron_slots_safe(&mut self, _visitor: &mut EphemeronVisitor<'_>) {}

    /// Whether the concurrent marker may visit an old body of this type
    /// through [`Self::trace_concurrent_snapshot`] while the mutator runs. A body that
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
    /// Use immutable data or atomic reads only. A snapshot cannot be
    /// retained beyond the visit or used for relocation.
    fn trace_concurrent_snapshot(
        _snapshot: ConcurrentSnapshot<'_, Self>,
        _visitor: &mut ConcurrentSlotVisitor<'_>,
    ) -> bool {
        false
    }
}

/// Identical payload contract to `TraceFn`. Only the image walk passes
/// the relocation map, allowing each typed wrapper to inline slot updates.
type ImageTraceFn = unsafe fn(&mut TraceBody<'_>, &crate::Relocation);

/// A 256-entry array of `TraceFn` pointers, indexed by
/// [`GcHeader::type_tag`]. Empty slots stay `None`.
#[derive(Clone)]
pub struct TraceTable {
    table: [Option<TraceFn>; 256],
    // Unit cannot be a payload (zero-sized), so it marks unused tags.
    types: [TypeId; 256],
    remembered_table: [Option<TraceFn>; 256],
    /// Concurrent-marking visits include the registered type's lock policy.
    concurrent_table: [Option<ConcurrentTraceFn>; 256],
    ephemeron_table: [Option<EphemeronTraceFn>; 256],
    /// Drop functions used by the sweeper to invoke `T`'s `Drop`
    /// on dead objects (so e.g. boxed strings get their backing
    /// freed). `None` for plain-old-data types.
    drop_table: [Option<unsafe fn(&mut TraceBody<'_>)>; 256],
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
    finalize_table: [Option<unsafe fn(&mut TraceBody<'_>)>; 256],
    /// Rust type name behind each tag, captured at registration.
    /// Diagnostics only — [`crate::census`] renders it so a heap
    /// table reads as type names rather than bare tag bytes.
    name_table: [Option<&'static str>; 256],
    /// Each registered tag's [`SafeTraceable::MAP_WORD`] declaration.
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

    /// Check both tag and Rust type without handing out a dispatch pointer.
    #[inline]
    pub fn registered_as<T: SafeTraceable>(&self) -> bool {
        self.types[T::TYPE_TAG as usize] == TypeId::of::<T>()
    }

    /// Register a [`SafeTraceable`] implementation. The wrapper
    /// `trace_wrapper` casts the raw header pointer to `*mut T`
    /// (skipping the header) and forwards to `T::trace_slots_safe`.
    pub fn register<T: SafeTraceable>(&mut self) {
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
        unsafe fn trace_wrapper<T: SafeTraceable>(
            body: &mut TraceBody<'_>,
            visitor: &mut BodyTracer<'_>,
        ) {
            // SAFETY: dispatch selected the registered type for this exclusive body.
            unsafe { (*body.payload::<T>()).trace_slots_safe(visitor) }
        }
        unsafe fn drop_wrapper<T: SafeTraceable>(body: &mut TraceBody<'_>) {
            // SAFETY: dispatch selected the registered type for this exclusive body.
            unsafe { core::ptr::drop_in_place(body.payload::<T>()) }
        }
        unsafe fn remembered_wrapper<T: SafeTraceable>(
            body: &mut TraceBody<'_>,
            visitor: &mut BodyTracer<'_>,
        ) {
            // SAFETY: dispatch selected the registered type for this exclusive body.
            unsafe { (*body.payload::<T>()).trace_remembered_slots_safe(visitor) }
        }
        unsafe fn concurrent_wrapper<T: SafeTraceable>(
            body: &TraceBody<'_>,
            visitor: &mut ConcurrentSlotVisitor<'_>,
        ) -> bool {
            // The type fixes the lock policy at compile time.
            let mut read = || {
                // Registration binds the pinned payload to its exact reader.
                T::trace_concurrent_snapshot(
                    ConcurrentSnapshot {
                        body,
                        ty: std::marker::PhantomData,
                    },
                    visitor,
                )
            };
            if T::LAYOUT_LOCKED {
                body.header().with_layout_lock(read)
            } else {
                read()
            }
        }
        unsafe fn ephemeron_wrapper<T: SafeTraceable>(
            body: &mut TraceBody<'_>,
            visitor: &mut EphemeronVisitor<'_>,
        ) {
            // SAFETY: dispatch selected the registered type for this exclusive body.
            unsafe { (*body.payload::<T>()).trace_ephemeron_slots_safe(visitor) }
        }
        // Unlike marking, relocation must update *all* ephemeron edges.
        // A single typed dispatch lets types without weak entries compile
        // away the second visit. Strong slots must move before following
        // backing-store handles to their weak entries.
        unsafe fn image_wrapper<T: SafeTraceable>(
            body: &mut TraceBody<'_>,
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
                let mut visit = |slot: RelocationSlot<'_>| {
                    if let Some(offset) = relocation.relocate(slot.load().0) {
                        slot.relocate(RawGc(offset));
                    }
                };
                if let Some(trace) = T::IMAGE_SLOTS {
                    // As in trace_wrapper, registration guarantees that the
                    // header precedes a fully initialized, exclusive T.
                    let payload = body.payload::<T>();
                    trace(&mut *payload, &mut body_tracer(&mut visit));
                } else {
                    trace_wrapper::<T>(body, &mut body_tracer(&mut visit));
                }
                ephemeron_wrapper::<T>(body, &mut |key, values| {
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
        self.concurrent_table[tag] = T::CONCURRENT_MARKING.then_some(concurrent_wrapper::<T>);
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
        self.owns_outside_storage(tag) || self.has_finalizer(tag)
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
    pub(crate) fn get(&self, tag: u8) -> Option<TraceFn> {
        self.table[tag as usize]
    }

    /// The concurrent-marking visit of every registered type, `None` for a type the final pause visits.
    #[must_use]
    pub(crate) fn concurrent_entries(&self) -> [Option<ConcurrentTraceFn>; 256] {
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

    pub(crate) fn has_finalizer(&self, tag: u8) -> bool {
        self.finalize_table[tag as usize].is_some()
    }

    /// Register the host-ref release wrapper for a type that opts into
    /// [`ReleaseHostRefs`]. Also registers the payload type.
    pub fn register_host_release<T: ReleaseHostRefs>(&mut self) {
        unsafe fn release_wrapper<T: ReleaseHostRefs>(
            body: &mut TraceBody<'_>,
            table: &mut crate::host_refs::HostRefTable,
        ) {
            // SAFETY: dispatch selected the registered type for this exclusive body.
            unsafe { (*body.payload::<T>()).release_host_refs(table) }
        }
        let tag = <T as SafeTraceable>::TYPE_TAG as usize;
        self.register::<T>();
        self.host_release_table[tag] = Some(release_wrapper::<T>);
        self.cleanup_table[tag] = true;
    }

    /// Whether restore can sever external ownership for this payload.
    pub fn has_sever_restored(&self, tag: u8) -> bool {
        self.sever_restored_table[tag as usize].is_some()
    }

    /// # Safety
    /// The restore walk owns this body and its registration matches the image.
    pub(crate) unsafe fn sever_restored(&self, body: &mut TraceBody<'_>) -> bool {
        let Some(sever) = self.sever_restored_table[body.header().type_tag() as usize] else {
            return false;
        };
        // SAFETY: only the matching sever hook runs before relocation.
        unsafe { sever(body) };
        true
    }

    /// Register the restore-time sever wrapper for a type that opts
    /// into [`SeverRestoredPayload`]. Also registers the payload type.
    pub fn register_sever_restored<T: SeverRestoredPayload>(&mut self) {
        unsafe fn sever_wrapper<T: SeverRestoredPayload>(body: &mut TraceBody<'_>) {
            // SAFETY: dispatch selected the registered type for this exclusive body.
            unsafe { (*body.payload::<T>()).sever_restored_payload() }
        }
        let tag = <T as SafeTraceable>::TYPE_TAG as usize;
        self.register::<T>();
        self.sever_restored_table[tag] = Some(sever_wrapper::<T>);
    }

    /// Register the finalize wrapper for a type that opts into
    /// [`SafeFinalize`]. Also registers the payload type.
    pub fn register_finalize<T: SafeFinalize>(&mut self) {
        unsafe fn finalize_wrapper<T: SafeFinalize>(body: &mut TraceBody<'_>) {
            // SAFETY: dispatch selected the registered type for this exclusive body.
            unsafe { (*body.payload::<T>()).finalize_safe() }
        }
        let tag = <T as SafeTraceable>::TYPE_TAG as usize;
        self.register::<T>();
        self.finalize_table[tag] = Some(finalize_wrapper::<T>);
        self.cleanup_table[tag] = true;
    }

    /// Visit strong targets by value. Callers cannot retain or rewrite a
    /// field, even when a packed layout lends a temporary word.
    ///
    /// # Safety
    /// Same exclusive, live payload requirement as [`Self::trace`].
    #[inline]
    pub(crate) unsafe fn edges(&self, body: &mut TraceBody<'_>, visit: impl FnMut(RawGc)) {
        // SAFETY: caller provides the live registered body for this walk.
        observe_edges(|tracer| unsafe { self.trace(body, tracer) }, visit);
    }

    /// Invoke the trace function for `body`, if registered.
    ///
    /// # Safety
    ///
    /// The pinned body has a header whose type tag
    /// matches a registered entry. The payload must be initialized and
    /// exclusively available for the duration of this walk.
    #[inline]
    pub(crate) unsafe fn trace(&self, body: &mut TraceBody<'_>, visitor: &mut BodyTracer<'_>) {
        // SAFETY: precondition delegated to the caller.
        unsafe {
            let tag = body.header().type_tag();
            if let Some(f) = self.table[tag as usize] {
                f(body, visitor);
            }
        }
    }

    /// Invoke the remembered-parent trace function for `body`.
    ///
    /// # Safety
    ///
    /// Same payload-validity contract as [`Self::trace`]. The caller must be
    /// tracing an old remembered parent during a minor collection.
    #[inline]
    pub(crate) unsafe fn trace_remembered(
        &self,
        body: &mut TraceBody<'_>,
        visitor: &mut BodyTracer<'_>,
    ) {
        // SAFETY: the caller upholds the registered payload contract.
        unsafe {
            if let Some(trace) = self.remembered_table[body.header().type_tag() as usize] {
                trace(body, visitor);
            }
        }
    }

    /// Invoke the ephemeron trace function for `body`, if registered.
    ///
    /// # Safety
    ///
    /// Same payload-validity contract as [`Self::trace`].
    #[inline]
    pub(crate) unsafe fn trace_ephemerons(
        &self,
        body: &mut TraceBody<'_>,
        visitor: &mut EphemeronVisitor<'_>,
    ) {
        // SAFETY: precondition delegated to the caller.
        unsafe {
            let tag = body.header().type_tag();
            if let Some(f) = self.ephemeron_table[tag as usize] {
                f(body, visitor);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compressed::Gc;

    struct Leaf(#[allow(dead_code)] u64);

    impl SafeTraceable for Leaf {
        const TYPE_TAG: u8 = 0xA0;
        fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
    }

    struct Node {
        next: Gc<Node>,
    }

    impl SafeTraceable for Node {
        const TYPE_TAG: u8 = 0xA1;
        fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
            visitor.handle(&mut self.next);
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
