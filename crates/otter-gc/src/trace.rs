//! Type-tag → trace function dispatch table.
//!
//! Each tag selects a shared descriptor. A stopped walk checks the cell
//! extent and binds this descriptor once. The same binding serves tracing,
//! relocation, cleanup and terminal drop without a second dispatch table.
//!
//! # Contents
//!
//! - `TracePass` selects a borrowing walk. Reclamation consumes a separate token.
//! - `PayloadLayout` binds tracing, evacuation and destruction to one Rust type.
//! - `TraceFlags` packs the per-tag cleanup, drop and image policies.
//! - [ParallelTrace] permits stopped worker visits for transferable payloads.
//! - [`ConcurrentSnapshot`] — typed, pinned access for background readers.
//! - `TraceBody` — pinned header and payload access for registered hooks.
//! - [Restoring] overwrites foreign fields before any typed payload access.
//! - One terminal projection owns release, finalization and destruction.
//! - [`BodyTracer`] — exclusive field borrows for [`SafeTraceable`] bodies.
//! - Birth and evacuation report young edges during the same visit as the
//!   barrier or forwarding decision. Array ranges need no second header read.
//! - Stopped marking shades copied edges directly into the local worklist.
//!   Inspection receives copies. Evacuation borrows the
//!   actual fields. Concurrent marking uses explicit atomic snapshots.
//! - [Lifecycle] groups optional hooks only for tags that register them.
//! - [WordTrace] distinguishes variant-specific compressed handles,
//!   initialized slots, opaque slabs and shared windows.
//!   Tenured suffixes serialize independent owner and slab visits.
//! - [`TraceTable`] — the 256-entry dispatch array; `register::<T>`
//!   is the public entry point. A [RegisteredSnapshot] borrows the same
//!   descriptor while its worker has the page pinned.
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
mod image_fields;
pub use cell::{Resident, Restoring};
pub use image_fields::ImageScalar;

/// Writes one pinned body and its initialized suffix to zeroed native storage.
pub type ImagePayloadWriter<T> = fn(&crate::raw::Resident<'_, T>, &mut [u8]);
mod payload;
pub(crate) use cell::Owner as PayloadOwner;
mod snapshot;
use crate::compressed::RawGc;
pub(crate) use cell::{ClaimedCell, EvacuationTarget, Gray, TraceBody, TraceCell};
pub use snapshot::{ConcurrentSnapshot, SnapshotWord};
use std::any::TypeId;

mod slot;
pub(crate) use slot::RelocationSlot;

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
    Mark(&'a mut Vec<Gray>),
    Edges(&'a mut dyn FnMut(RawGc)),
    Birth(&'a mut dyn FnMut(RawGc, bool) -> bool),
    Evacuate(&'a mut dyn FnMut(RelocationSlot<'_>) -> bool),
    Slots(&'a mut dyn FnMut(RelocationSlot<'_>)),
}

impl<'a> BodyTracer<'a> {
    /// A stopped drain shades the registered edges of each live body.
    #[inline]
    fn marking(local: &'a mut Vec<Gray>) -> Self {
        Self {
            target: TraceTarget::Mark(local),
        }
    }

    /// An old array must keep exactly the ranges containing young targets.
    #[inline]
    pub(crate) fn evacuation(visit: &'a mut dyn FnMut(RelocationSlot<'_>) -> bool) -> Self {
        Self {
            target: TraceTarget::Evacuate(visit),
        }
    }

    #[inline]
    pub(crate) fn birth(visit: &'a mut dyn FnMut(RawGc, bool) -> bool) -> Self {
        Self {
            target: TraceTarget::Birth(visit),
        }
    }

    #[inline]
    fn visit<'s, const ARRAY: bool>(
        &mut self,
        edge: RawGc,
        slot: impl FnOnce() -> RelocationSlot<'s>,
    ) -> bool {
        match &mut self.target {
            TraceTarget::Mark(local) => {
                if let Some(gray) = crate::GcEdge::from_raw(edge).and_then(crate::GcEdge::shade) {
                    local.push(gray);
                }
            }
            TraceTarget::Edges(visit) => visit(edge),
            TraceTarget::Slots(visit) => visit(slot()),
            TraceTarget::Birth(visit) => return visit(edge, ARRAY),
            TraceTarget::Evacuate(visit) => return visit(slot()),
        }
        false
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

/// Read-only concurrent marking consumes one already classified offset.
pub type ConcurrentSlotVisitor<'a> = dyn FnMut(RawGc) + 'a;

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

/// Which part of a word tail a stopped trace must inspect.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WordPass {
    /// Include every live edge, including during publication and image relocation.
    Full,
    /// Scan the remembered range and retain edges that remain young.
    Remembered,
}

/// A typed tail walk in addition to the fixed fields. A pending stack
/// value never receives a tail. Native windows keep their shared cells.
///
/// ```compile_fail,E0277
/// use otter_gc::{trace::WordTrace, test_support::OpaqueLeaf};
/// let _ = WordTrace::<OpaqueLeaf>::new(|_, _, _, _| {});
/// ```
pub struct WordTrace<T>(WordWalk<T>);

type ExclusiveWalk<T> = fn(&mut T, &mut [u64], &mut BodyTracer<'_>, WordPass);
type SharedWalk<T> = fn(&T, &[std::cell::Cell<u64>], &mut BodyTracer<'_>, WordPass);

type VisitWord = fn(&mut u64, &mut BodyTracer<'_>);

enum WordWalk<T> {
    Handles(fn(&T) -> usize),
    Initialized(VisitWord),
    Exclusive(ExclusiveWalk<T>),
    Shared(SharedWalk<T>),
}

impl<T: crate::heap::DensePayload> WordTrace<T> {
    /// Limit reads to the live prefix. Alignment slack may follow it.
    pub const fn new(visit: ExclusiveWalk<T>) -> Self {
        assert!(!T::CONCURRENT_MARKING || T::LAYOUT_LOCKED);
        assert!(size_of::<T>().is_multiple_of(align_of::<u64>()));
        Self(WordWalk::Exclusive(visit))
    }
}

impl<T: crate::heap::WordPayload<Word = u64>> WordTrace<T> {
    /// Every trailing word is initialized, including optional extension slots.
    pub const fn initialized(visit: VisitWord) -> Self {
        assert!(size_of::<T>().is_multiple_of(align_of::<u64>()));
        Self(WordWalk::Initialized(visit))
    }
}

impl<T: crate::heap::WordPayload<Word = crate::heap::SharedWord>> WordTrace<T> {
    /// Lend shared cells during relocation. A native window may still
    /// borrow the initialized prefix, even during a stopped collection.
    pub const fn shared(visit: SharedWalk<T>) -> Self {
        assert!(size_of::<T>().is_multiple_of(align_of::<u64>()));
        Self(WordWalk::Shared(visit))
    }
}

impl<T: SafeTraceable> WordTrace<T> {
    /// A fixed length in the owner, independent of any variant tag.
    pub(crate) const fn handles(length: fn(&T) -> usize) -> Self {
        assert!(size_of::<T>().is_multiple_of(align_of::<u32>()));
        Self(WordWalk::Handles(length))
    }

    /// Installation owns all slots until the first publication. Derive a
    /// shared window only after the initializer's exclusive tail borrow ends.
    #[inline(always)]
    pub(crate) fn birth(
        self,
        cell: crate::GcRef<'_, T>,
        body: &mut T,
        words: crate::heap::BirthWords<'_>,
        visitor: &mut BodyTracer<'_>,
    ) {
        use crate::heap::BirthWords;
        match (self.0, words) {
            (WordWalk::Handles(count), BirthWords::None) => {
                let n = count(body);
                if n != 0 {
                    cell.with_read_pin(|pin| {
                        for &edge in pin.handle_prefix::<T>(n) {
                            visitor.compressed_word(&mut { edge });
                        }
                    });
                }
            }
            (WordWalk::Exclusive(visit), BirthWords::Initialized(words)) => {
                visit(body, words, visitor, WordPass::Full)
            }
            (WordWalk::Initialized(visit), BirthWords::Initialized(words)) => {
                for word in words {
                    visit(word, visitor);
                }
            }
            (WordWalk::Initialized(visit), BirthWords::Sequential) => {
                // A full-bank plan wrote every slot without a zeroing pass.
                // The birth barrier only observes edges, never relocates.
                // End the initializer borrow before reading the installed bank.
                cell.with_read_pin(|pin| {
                    for &bits in pin.initialized_tail::<T>() {
                        visit(&mut { bits }, visitor);
                    }
                });
            }
            (WordWalk::Shared(visit), _) => cell
                .with_read_pin(|pin| visit(body, pin.shared_tail::<T>(), visitor, WordPass::Full)),
            _ => panic!("word trace requires matching typed allocation"),
        }
    }
}

/// A stopped pass borrows its visitor only for one typed call. The
/// concurrent reader is selected separately from the pinned registration.
enum TracePass<'call, 'visitor> {
    Full(&'call mut BodyTracer<'visitor>),
    Remembered(&'call mut BodyTracer<'visitor>),
    Ephemerons(&'call mut EphemeronVisitor<'visitor>),
    Image(&'call crate::Relocation),
}

/// Relocate strong handles before following them to weak storage. Slots
/// shared by several owners may already point into the destination.
fn relocate_body<T: SafeTraceable>(cell: &mut TraceCell<'_>, relocation: &crate::Relocation) {
    let mut visit = |slot: RelocationSlot<'_>| {
        if let Some(offset) = relocation.relocate(slot.load().0) {
            slot.relocate(RawGc(offset));
        }
    };
    let trace = T::IMAGE_SLOTS.unwrap_or(T::trace_slots_safe);
    let mut tracer = body_tracer(&mut visit);
    let body = cell.trace_fields::<T>(trace, &mut tracer, WordPass::Full);
    let mut relocate = |slot: &mut RawGc| {
        if let Some(offset) = relocation.relocate(slot.0) {
            *slot = RawGc(offset);
        }
    };
    body.trace_ephemeron_slots_safe(&mut |key, values| {
        relocate(key);
        values(&mut relocate);
    });
}

/// The payload must be initialized, exclusively borrowed and registered as T.
type TraceFn = fn(&mut TraceCell<'_>, TracePass<'_, '_>);

/// Function-pointer signature of a concurrent-marking visit: `false` when the
/// body's current layout cannot be read beside the mutator, and the final
/// pause must visit it instead.
type ConcurrentTraceFn = fn(RegisteredSnapshot<'_>, &mut ConcurrentSlotVisitor<'_>) -> bool;

/// A pinned old cell with immutable registration from its own marking job.
/// It cannot be converted to a stopped cell or grant exclusive access.
struct RegisteredSnapshot<'a> {
    body: &'a TraceBody<'a>,
    layout: &'static PayloadLayout,
}

/// An exclusive lifecycle hook. Its context type also identifies the phase:
/// only host release receives the table. Both hooks require an initialized body.
trait PayloadHook<T: SafeTraceable> {
    fn run(&mut self, body: &mut T);
}

struct Finalize;

impl<T: SafeFinalize> PayloadHook<T> for Finalize {
    fn run(&mut self, body: &mut T) {
        body.finalize_safe();
    }
}

impl<T: ReleaseHostRefs> PayloadHook<T> for crate::host_refs::HostRefTable {
    fn run(&mut self, body: &mut T) {
        body.release_host_refs(crate::host_refs::HostSlots(self));
    }
}

type HookFn<H> = fn(&mut dyn std::any::Any, &mut H);

fn run_hook<T: SafeTraceable, H: PayloadHook<T>>(body: &mut dyn std::any::Any, hook: &mut H) {
    hook.run(body.downcast_mut::<T>().expect("registered lifecycle type"));
}

/// Sweep-time hook for bodies that name entries in the isolate's
/// [`crate::host_refs::HostRefTable`]. A finalizer cannot release the
/// slot — it runs against the body alone, with no heap in reach — so
/// the sweep invokes this with the table before finalize and drop.
pub trait ReleaseHostRefs: SafeTraceable {
    /// Release every host-ref index this body holds.
    fn release_host_refs(&mut self, table: crate::host_refs::HostSlots<'_>);
}

/// Repair copied, process-local fields before tracing the restored image.
/// Every foreign owner must be replaced exactly once without inspecting
/// its old contents. The hook receives only write access to direct fields.
pub trait SeverRestoredPayload: SafeTraceable + Sized {
    /// Install independent state for every copied host allocation or cache.
    fn sever_restored_payload(body: Restoring<'_, Self>);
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
    /// Rust runs its destructor. Must not allocate inside
    /// the GC heap, must not run user JavaScript, and must not
    /// re-enter the same heap.
    fn finalize_safe(&mut self);
}

/// Weak processing required by every instance of a registered layout.
/// All three kinds participate in the nursery ephemeron fixpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeakKind {
    /// A weak table whose live keys can retain values.
    Ephemeron,
    /// An individually clearable weak reference.
    WeakRef,
    /// A table with cleanup work after unreachable targets are removed.
    FinalizationRegistry,
}

/// Permission to lend this exact payload to a helper during a stopped
/// collection. Only the exclusive visitor moves between threads. Atomic
/// snapshots use their own read-only contract.
///
/// ```compile_fail,E0599
/// use otter_gc::trace::ParallelTrace;
/// let _ = ParallelTrace::<std::rc::Rc<u32>>::ENABLED;
/// ```
pub struct ParallelTrace<T>(std::marker::PhantomData<fn(T) -> T>);

impl<T: Send> ParallelTrace<T> {
    /// This payload can be exclusively borrowed on a helper.
    pub const ENABLED: Self = Self(std::marker::PhantomData);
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
pub trait SafeTraceable: Sized + 'static {
    /// Unique 8-bit type tag — the table index. Implementations
    /// must coordinate to avoid collisions.
    const TYPE_TAG: u8;

    /// Small page records of this type travel as a single owned value.
    /// Larger reservations keep their variable bank. This choice changes
    /// neither the cell size nor the set of edges visible to the collector.
    const INLINE_RECORD: bool = false;

    /// Capture requires an explicit writer for every live body. Its buffer
    /// is zeroed and spans the fixed record and the complete physical tail.
    /// Use [crate::image_scalars!] to check the fixed prefix exhaustively.
    const IMAGE_WRITER: Option<ImagePayloadWriter<Self>> = None;

    /// Register only after initialization or after a successful image restore.
    /// Copying or promoting an existing cell rewrites its entry in place.
    const WEAK_KIND: Option<WeakKind> = None;

    /// What this body keeps in its first word; see [`crate::cell_map`].
    const MAP: crate::cell_map::MapLayout<Self> = crate::cell_map::MapLayout::INTERNAL;

    /// Set only for bodies whose trace updates slots without deriving any
    /// state from other bodies. By default restore repeats the trace after
    /// all strong and weak edges in the image have reached their final homes.
    const IMAGE_TRACE_ONCE: bool = false;

    /// Lend all strong fields outside [Self::WORD_TRACE] to the collector.
    /// Do not allocate or retain the tracer. Tagged and aggregate fields
    /// use their own typed field walks.
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>);

    /// Additional strong slots in a typed inline word tail. The collector
    /// borrows the tail from the allocation independently of the fixed body.
    const WORD_TRACE: Option<WordTrace<Self>> = None;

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
    /// Word tails use [Self::WORD_TRACE] and are automatically excluded.
    /// Bodies accessing other trailing storage from [Self::trace_slots_safe]
    /// must override this method and trace only the pending fields.
    fn trace_pending_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        self.trace_slots_safe(visitor);
    }

    /// Lend weak keys separately from their conditional values.
    /// Most heap objects are not ephemeron tables and keep this
    /// no-op implementation.
    fn trace_ephemeron_slots_safe(&mut self, _visitor: &mut EphemeronVisitor<'_>) {}

    /// Permit exclusive visits from helpers during parallel marking and
    /// evacuation. The collector handles thread-local payloads itself.
    const PARALLEL_TRACE: Option<ParallelTrace<Self>> = None;

    /// A freshly copied body may complete its strong walk by snapshot
    /// when this guard accepts and every sampled edge is old. Opt in only
    /// when the snapshot covers every strong slot and no other work (such
    /// as repairing self-relative fields) is required after a move.
    const COPY_SNAPSHOT: Option<fn(&ConcurrentSnapshot<'_, Self>) -> bool> = None;

    /// Whether the concurrent marker may visit an old body of this type
    /// through [`Self::trace_concurrent_snapshot`] while the mutator runs. A body that
    /// does not opt in is visited in the final marking pause instead.
    const CONCURRENT_MARKING: bool = false;

    /// Select direct typed handle loads in [ConcurrentSnapshot]. The
    /// collector excludes exclusive Rust body edits for this snapshot.
    /// Native code must publish each handle with a single aligned u32 store.
    /// This flag only covers the fixed fields during concurrent marking.
    const SNAPSHOT_HANDLES: bool = false;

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

/// One byte per tag. A direct flag test keeps admission and disposal
/// independent of the cold lifecycle function tables.
#[derive(Clone, Copy, Default)]
struct TraceFlags(u8);

impl TraceFlags {
    const DROP: u8 = 1;
    const CLEANUP: u8 = 2;
    const IMAGE_ONCE: u8 = 4;
    const FINALIZE: u8 = 8;
    const SEVER: u8 = 16;
    const PARALLEL: u8 = 32;
    const COPY: u8 = 64;

    fn of<T: SafeTraceable>() -> Self {
        let drop = if std::mem::needs_drop::<T>() {
            Self::DROP | Self::CLEANUP
        } else {
            0
        };
        let mut flags = drop;
        if T::IMAGE_TRACE_ONCE {
            flags |= Self::IMAGE_ONCE;
        }
        if T::PARALLEL_TRACE.is_some() {
            flags |= Self::PARALLEL;
        }
        if T::COPY_SNAPSHOT.is_some() {
            flags |= Self::COPY;
        }
        Self(flags)
    }

    #[inline]
    fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }
}

/// The handler and its Rust layout are registered as one immutable unit.
struct PayloadLayout {
    ty: TypeId,
    minimum_bytes: usize,
    write_image: Option<fn(TraceBody<'_>, &mut [u8])>,
    name: fn() -> &'static str,
    map_word: crate::cell_map::MapWord,
    weak_kind: Option<WeakKind>,
    trace: TraceFn,
    evacuate: fn(cell::MoveSource<'_>, crate::page::FreshCell<'_>, crate::header::GcHeader),
    retire: fn(cell::Retired<'_>, Option<&Lifecycle>, Option<&mut crate::host_refs::HostRefTable>),
    concurrent: Option<ConcurrentTraceFn>,
    copy_snapshot: Option<fn(RegisteredSnapshot<'_>) -> Option<usize>>,
}

/// Cold operations only. Reclamation reads both hooks from one row.
/// Cloning a table shares its rows until the first local registration.
#[derive(Clone, Copy, Default)]
struct Lifecycle {
    release: Option<HookFn<crate::host_refs::HostRefTable>>,
    finalize: Option<HookFn<Finalize>>,
    sever: Option<fn(TraceCell<'_>)>,
}

/// One descriptor per tag. Immutable registrations are shared across heaps,
/// while each heap selects its own cleanup and restoration policies.
#[derive(Clone)]
pub struct TraceTable {
    layouts: [Option<&'static PayloadLayout>; 256],
    flags: [TraceFlags; 256],
    // FREE_TAG cannot register, leaving one byte value for an absent row.
    hook_index: [Option<std::num::NonZeroU8>; 256],
    hooks: Option<std::sync::Arc<Vec<Lifecycle>>>,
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
            layouts: [None; 256],
            flags: [TraceFlags(0); 256],
            hook_index: [None; 256],
            hooks: None,
        }
    }

    #[inline]
    fn lifecycle(&self, tag: u8) -> Option<&Lifecycle> {
        let row = self.hook_index[tag as usize]?;
        Some(&self.hooks.as_ref().expect("registered hooks")[usize::from(row.get()) - 1])
    }

    fn register_hooks<T: SafeTraceable>(&mut self) -> &mut Lifecycle {
        self.register::<T>();
        let rows = std::sync::Arc::make_mut(self.hooks.get_or_insert_with(Default::default));
        let index = self.hook_index[T::TYPE_TAG as usize].get_or_insert_with(|| {
            rows.push(Lifecycle::default());
            std::num::NonZeroU8::new(u8::try_from(rows.len()).expect("at most 255 registered tags"))
                .expect("one-based hook index")
        });
        &mut rows[usize::from(index.get()) - 1]
    }

    /// Check both tag and Rust type without handing out a dispatch pointer.
    #[inline]
    pub fn registered_as<T: SafeTraceable>(&self) -> bool {
        self.layouts[T::TYPE_TAG as usize].is_some_and(|layout| layout.ty == TypeId::of::<T>())
    }

    /// Erased property keys can retain any registered cell, but do not
    /// grant a typed payload borrow.
    #[inline]
    pub(crate) fn matches_root<T: 'static>(&self, tag: u8) -> bool {
        self.layouts[tag as usize].is_some_and(|layout| {
            TypeId::of::<T>() == TypeId::of::<()>() || layout.ty == TypeId::of::<T>()
        })
    }

    /// Register one typed handler for all stopped walks of this payload.
    pub fn register<T: SafeTraceable>(&mut self) {
        const {
            assert!(align_of::<T>() <= crate::OBJECT_ALIGNMENT);
            // Every registered cell includes a real payload after the header.
            assert!(
                size_of::<T>() != 0,
                "GC payloads must occupy at least one byte"
            );
        }
        assert!(
            T::TYPE_TAG != crate::header::FREE_TAG,
            "FREE_TAG is reserved for free-space fillers"
        );
        fn trace_wrapper<T: SafeTraceable>(cell: &mut TraceCell<'_>, pass: TracePass<'_, '_>) {
            match pass {
                TracePass::Full(visitor) => cell.visit_words::<T>(visitor, WordPass::Full),
                TracePass::Remembered(visitor) => {
                    cell.visit_words::<T>(visitor, WordPass::Remembered)
                }
                TracePass::Ephemerons(visitor) => {
                    cell.project::<T>().trace_ephemeron_slots_safe(visitor)
                }
                TracePass::Image(relocation) => relocate_body::<T>(cell, relocation),
            }
        }
        fn concurrent_wrapper<T: SafeTraceable>(
            snapshot: RegisteredSnapshot<'_>,
            visitor: &mut ConcurrentSlotVisitor<'_>,
        ) -> bool {
            let RegisteredSnapshot { body, layout } = snapshot;
            assert_eq!(layout.ty, TypeId::of::<T>(), "wrong snapshot payload type");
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
            if T::LAYOUT_LOCKED || T::SNAPSHOT_HANDLES {
                body.header().with_layout_lock(read)
            } else {
                read()
            }
        }
        let tag = T::TYPE_TAG as usize;
        if self.layouts[tag].is_some() {
            assert!(
                self.registered_as::<T>(),
                "trace tag {tag} already registered with a different type"
            );
            return;
        }
        let layout: &'static PayloadLayout = const {
            &PayloadLayout {
                ty: TypeId::of::<T>(),
                write_image: if T::IMAGE_WRITER.is_some() {
                    Some(|body, dst| body.write_image::<T>(dst))
                } else {
                    None
                },
                minimum_bytes: size_of::<crate::page::Prefix<T>>(),
                name: std::any::type_name::<T>,
                map_word: T::MAP.declaration,
                weak_kind: T::WEAK_KIND,
                trace: trace_wrapper::<T>,
                evacuate: |source, target, header| source.transfer::<T>(target, header),
                retire: payload::retire::<T>,
                copy_snapshot: if T::COPY_SNAPSHOT.is_some() {
                    assert!(T::CONCURRENT_MARKING && !T::LAYOUT_LOCKED);
                    Some(snapshot::scan_copy::<T>)
                } else {
                    None
                },
                concurrent: if T::CONCURRENT_MARKING {
                    Some(concurrent_wrapper::<T>)
                } else {
                    None
                },
            }
        };
        self.layouts[tag] = Some(layout);
        self.flags[tag] = TraceFlags::of::<T>();
    }

    #[inline]
    pub(crate) fn parallel_trace(&self, tag: u8) -> bool {
        self.flags[tag as usize].has(TraceFlags::PARALLEL)
    }

    #[inline]
    pub(crate) fn can_share_copy(&self, tag: u8) -> bool {
        self.flags[tag as usize].has(TraceFlags::PARALLEL | TraceFlags::COPY)
    }

    pub(crate) fn needs_image_retrace(&self, tag: u8) -> bool {
        !self.flags[tag as usize].has(TraceFlags::IMAGE_ONCE)
    }

    /// Whether a dead body of `tag` has a reclamation hook — drop, finalize
    /// or host release — so the young generation must track it.
    #[inline]
    #[must_use]
    pub fn needs_cleanup(&self, tag: u8) -> bool {
        self.flags[tag as usize].has(TraceFlags::CLEANUP)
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
        self.layouts[tag as usize]
            .map_or(crate::cell_map::MapWord::Internal, |layout| layout.map_word)
    }

    /// Rust type name registered under `tag`, or `None` when no
    /// type has been registered there yet.
    #[inline]
    #[must_use]
    pub fn name(&self, tag: u8) -> Option<&'static str> {
        self.layouts[tag as usize].map(|layout| (layout.name)())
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
    /// The entire registered fixed payload must fit. Trailing bytes are
    /// permitted up to the cage boundary, including large-object regions.
    #[inline]
    #[must_use]
    pub fn header_could_be_live(&self, offset: u32, size_bytes: u32, type_tag: u8) -> bool {
        if self.layouts[type_tag as usize]
            .is_none_or(|layout| (size_bytes as usize) < layout.minimum_bytes)
        {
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
        self.flags[tag as usize].has(TraceFlags::DROP)
    }

    pub(crate) fn has_finalizer(&self, tag: u8) -> bool {
        self.flags[tag as usize].has(TraceFlags::FINALIZE)
    }

    pub(crate) fn releases_hosts<T: ReleaseHostRefs>(&self) -> bool {
        self.registered_as::<T>()
            && self
                .lifecycle(T::TYPE_TAG)
                .is_some_and(|row| row.release.is_some())
    }

    /// Register the host-ref release wrapper for a type that opts into
    /// [`ReleaseHostRefs`]. Also registers the payload type.
    pub fn register_host_release<T: ReleaseHostRefs>(&mut self) {
        let tag = <T as SafeTraceable>::TYPE_TAG as usize;
        self.register_hooks::<T>().release = Some(run_hook::<T, crate::host_refs::HostRefTable>);
        self.flags[tag].0 |= TraceFlags::CLEANUP;
    }

    /// Whether restore can sever external ownership for this payload.
    pub fn has_sever_restored(&self, tag: u8) -> bool {
        self.flags[tag as usize].has(TraceFlags::SEVER)
    }

    /// Register the restore-time sever wrapper for a type that opts
    /// into [`SeverRestoredPayload`]. Also registers the payload type.
    pub fn register_sever_restored<T: SeverRestoredPayload>(&mut self) {
        let tag = <T as SafeTraceable>::TYPE_TAG as usize;
        self.register_hooks::<T>().sever = Some(|cell| Restoring::<T>::repair(cell));
        self.flags[tag].0 |= TraceFlags::SEVER;
    }

    /// Register the finalize wrapper for a type that opts into
    /// [`SafeFinalize`]. Also registers the payload type.
    pub fn register_finalize<T: SafeFinalize>(&mut self) {
        let tag = <T as SafeTraceable>::TYPE_TAG as usize;
        self.register_hooks::<T>().finalize = Some(run_hook::<T, Finalize>);
        self.flags[tag].0 |= TraceFlags::CLEANUP | TraceFlags::FINALIZE;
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
    fn lifecycle_rows_are_sparse_and_isolated_after_clone() {
        let mut table = TraceTable::new();
        table.register::<Leaf>();
        assert!(table.hooks.is_none());
        assert!(size_of::<TraceTable>() <= 256 * (size_of::<usize>() + 2) + size_of::<usize>());
        table.register_hooks::<Leaf>();
        table.register_hooks::<Leaf>();
        assert_eq!(table.hooks.as_ref().unwrap().len(), 1);
        let mut copy = table.clone();
        assert!(std::ptr::eq(
            table.lifecycle(Leaf::TYPE_TAG).unwrap(),
            copy.lifecycle(Leaf::TYPE_TAG).unwrap()
        ));
        copy.register_hooks::<Node>();
        assert!(copy.lifecycle(Node::TYPE_TAG).is_some());
        assert!(table.lifecycle(Node::TYPE_TAG).is_none());
        assert_eq!(table.hooks.unwrap().len(), 1);
    }

    #[test]
    fn register_and_lookup() {
        let mut t = TraceTable::new();
        t.register::<Leaf>();
        t.register::<Node>();
        assert!(t.registered_as::<Leaf>());
        assert!(t.registered_as::<Node>());
        assert!(t.name(0).is_none());
        assert!(!t.header_could_be_live(0, crate::header::HEADER_SIZE as u32, Leaf::TYPE_TAG));
        assert_eq!(t.name(Node::TYPE_TAG), Some(std::any::type_name::<Node>()));
    }

    #[test]
    fn registration_collision_preserves_the_original_layout() {
        struct Impostor(#[allow(dead_code)] u64);
        impl SafeTraceable for Impostor {
            const TYPE_TAG: u8 = Leaf::TYPE_TAG;
            const CONCURRENT_MARKING: bool = true;
            const MAP: crate::cell_map::MapLayout<Self> = crate::cell_map::MapLayout::new(
                crate::cell_map::MapWord::Shape,
                std::mem::offset_of!(Self, 0),
                |v: &Self| v.0 as u32,
            );
            fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
        }

        let mut original = TraceTable::new();
        original.register::<Leaf>();
        let mut cloned = original.clone();
        let collision = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cloned.register::<Impostor>();
        }));
        assert!(collision.is_err());
        assert!(cloned.registered_as::<Leaf>());
        assert!(!cloned.registered_as::<Impostor>());
        assert_eq!(cloned.map_word(Leaf::TYPE_TAG), Leaf::MAP.declaration);
        assert!(
            cloned.layouts[Leaf::TYPE_TAG as usize]
                .unwrap()
                .concurrent
                .is_none()
        );

        // Even matching tags and widths do not authorize a different
        // Rust type. Reject it before a reference can be formed.
        let mut heap = crate::GcHeap::new().unwrap();
        heap.register_traceable::<Leaf>();
        heap.alloc(Leaf(17)).unwrap();
        let mut visited = false;
        heap.stopped_pages().visit(
            |_| true,
            |_, cell| {
                let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = cell.project::<Impostor>();
                }));
                assert!(rejected.is_err());
                assert_eq!(cell.project::<Leaf>().0, 17);
                visited = true;
            },
        );
        assert!(visited);

        let mut unrelated = TraceTable::new();
        unrelated.register::<Impostor>();
        assert_eq!(
            unrelated.map_word(Leaf::TYPE_TAG),
            Impostor::MAP.declaration
        );
        assert!(
            unrelated.layouts[Leaf::TYPE_TAG as usize]
                .unwrap()
                .concurrent
                .is_some()
        );
    }
}
