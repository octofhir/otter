//! Production-grade page-based generational tracing GC for the Otter
//! new-engine VM.
//!
//! Page-based heap with a 4 GiB pointer-compression cage, semispace
//! young-gen scavenger (parallel copying), tri-color mark-sweep old-gen,
//! generational + Dijkstra-insertion write barriers, type-tag
//! function-pointer trace dispatch, RAII handle scopes, Chrome
//! DevTools `.heapsnapshot` export.
//!
//! # Contents
//!
//! - [`root_arena`] — dense generational root storage.
//! - [`compressed`] — pointer compression: cage + `Gc<T>`.
//! - [`header`] — 8-byte `GcHeader`.
//! - [`page`] — 256 KiB pages, card table.
//! - [`space`] — `NewSpace`, `OldSpace`, `LargeObjectSpace`.
//! - [`trace`] — `TraceTable`, `SafeTraceable` trait.
//! - [`store`] — safe write-barrier child enumeration for VM stores.
//! - [`marking`] — tri-color worklist.
//! - [`scavenger`] — parallel copying young-generation scavenger.
//! - `gc_threads` — the heap's collection helper threads.
//! - [`barrier`] — write barriers.
//! - [`handle`] — `Local`, `HandleScope`, and internal persistent
//!   roots.
//! - [`branded`] — experimental isolate-branded session/root API.
//! - [`heap`] — `GcHeap` orchestrator.
//! - [`collection_goal`] — physical-memory intent of one full request.
//! - [`external`] — RAII accounting for native backing stores.
//! - [`external_refs`] — isolate-local interner for non-GC addresses
//!   (Rust function entries) that bodies reference by index.
//! - [`extra_roots`] — heap-registered callbacks for runtime-owned roots.
//! - [`isolate_data`] — the embedder's per-isolate state the heap owns.
//! - [`frame_roots`] forwards typed nursery edges.
//! - [`FrameRoots`] owns queued interpreter inputs during collection.
//! - [`finalize`] — raw weak-reference and finalization bookkeeping.
//! - [`image_codec`] — byte writer/reader of the startup image.
//! - `image_cage` — exclusive capture-cage rebasing during image relocation.
//! - [`oom`] — `OutOfMemory` error.
//! - [`os_memory`] — resident set and host free memory from the OS.
//! - [`stats`] — per-heap counters and per-type rows.
//! - [`observation`] — bounded owned records of synchronous collection service.
//! - [`snapshot`] — Rust-side heap snapshot + retained-size walker.
//! - [`census`] — per-space, per-type-tag heap census.
//! - [`test_support`] — public SafeTraceable helpers for downstream
//!   tests that keep `forbid(unsafe_code)`.
//! - [`devtools_snapshot`] — Chrome `.heapsnapshot` writer.
//!
//! # Invariants
//!
//! - `unsafe_code` is permitted only inside this crate (per
//!   GC API/unsafe-boundary docs); every other `crates/*` crate keeps the
//!   workspace `forbid(unsafe_code)`.
//! - Every `unsafe` block carries a `// SAFETY:` comment; every
//!   public `unsafe fn` documents preconditions in a `# Safety`
//!   docstring section.
//! - Pointer compression: every `Gc<T>` is a `u32` offset within a
//!   single process-global cage; `Gc::null()` decompresses to the
//!   reserved page-0 area, never to a real allocation.
//! - One isolate = one thread; `GcHeap` is `!Sync`, the cage is
//!   shared across heaps in the same process.
//!
//! # See also
//!
//! - [GC API](../../../docs/book/src/engine/gc-api.md)
//! - [Runtime architecture](../../../docs/book/src/engine/architecture.md)

/// Object alignment used everywhere in the GC. Every payload
/// starts at a multiple of this; cell size in bump alloc is the
/// same.
pub const OBJECT_ALIGNMENT: usize = 8;

#[doc(hidden)]
pub mod barrier;
pub mod branded;
pub mod cell_map;
pub mod census;
pub mod collection_goal;
#[doc(hidden)]
pub mod compressed;
pub mod devtools_snapshot;
#[doc(hidden)]
pub mod ephemeron;
pub mod external;
pub mod external_refs;
pub mod extra_roots;
#[doc(hidden)]
pub mod finalize;
mod frame_queue;
pub mod frame_roots;
#[doc(hidden)]
pub mod gc_threads;
pub mod handle;
pub mod header;
pub mod heap;
pub mod heap_image;
pub mod host_refs;
mod image_cage;
pub mod image_codec;
pub mod isolate_data;
pub mod lab;
#[doc(hidden)]
pub mod marking;
pub mod observation;
pub mod oom;
pub mod os_memory;
pub mod page;
pub mod pretenuring;
pub mod read_right;
pub mod root_arena;
#[doc(hidden)]
pub mod scavenger;
pub mod self_contained;
pub mod snapshot;
pub mod space;
pub mod stats;
pub mod store;
pub mod test_support;
#[doc(hidden)]
pub mod trace;

pub use branded::{GcSession, Root, Weak, with_gc_session};
pub use census::{HeapCensus, LivePayload, SpaceCensus, TagRow};
pub use collection_goal::FullGcGoal;
pub use compressed::{CageStats, Gc, cage_base, cage_size, cage_stats, init_cage_with_size};
pub use external::{ExternalMemory, SharedExternalMemory};
pub use external_refs::{ExternalRefTable, NO_EXTERNAL_REF};
pub use extra_roots::{ExtraRootSource, RootSet, RootTrace};
pub use frame_queue::{FramePublication, FrameRoots};
pub use frame_roots::RootRelocator;
pub use handle::{EscapableHandleScope, HandleScope, HandleStack, Local};
pub use header::{GcHeader, MarkColor};
pub use heap::{
    CellCarve, EmptyRoots, GcHeap, HeapStats, MachineAllocationWindow, OLD_LAB_BYTES,
    PostMarkProcessor, SitePlacement, read_payload,
};
pub use heap_image::{HeapImage, ImageError, ImageOffset, Relocation};
pub use isolate_data::IsolateData;
pub use lab::{LAB_BIRTH_MASK_OFFSET, LAB_LIMIT_OFFSET, LAB_TOP_OFFSET, LinearAllocationArea};
pub use observation::{
    GcPauseCapture, GcPauseCaptureError, GcPauseKind, GcPauseOutcome, GcPauseRecord,
    GcPauseTrigger, HeapOccupancy,
};
pub use oom::OutOfMemory;
pub use page::{CARD_SIZE, PAGE_SIZE, Page, SpaceKind};
pub use root_arena::RootStorage;
pub use self_contained::{EscapeRow, SelfContainmentAudit};
pub use snapshot::{HeapSnapshot, SnapshotObject};
pub use stats::{GcStats, TYPE_TAG_COUNT, TypeStats};
pub use store::{GcEdge, GcStore};
pub use trace::{BodyTracer, SafeFinalize, SafeTraceable};

/// Raw collector backend types used by audited VM adapter layers.
///
/// Normal builtin/native/module authors should not import this module.
/// Use [`Gc`], [`Local`], [`Root`], [`Weak`], [`GcStore`], and
/// context methods such as `NativeCtx::record_write` instead.
#[doc(hidden)]
pub mod raw {
    pub use crate::compressed::{AtomicWeakSlot, RawGc};
    pub use crate::heap::PendingRoots;
    pub use crate::image_cage::rebase_image_address;
    pub use crate::trace::{ConcurrentSlotVisitor, TraceTable, load_concurrent_slot};
}

// ---------------------------------------------------------------------------
// `!Send + !Sync` static assertions.
//
// Every GC primitive is bound to a single mutator thread. These compile-time
// checks make the single-mutator invariant visible to the type system: any
// future edit that accidentally adds `Send`/`Sync` to one of these handles will
// fail to compile, and `tokio::spawn` callers cannot capture them in `Send`
// futures (see compile-fail fixtures under
// `crates/otter-vm/tests/compile_fail/`).
//
// Spec:
// - <https://tc39.es/ecma262/#sec-agents> (one mutator per agent)
// ---------------------------------------------------------------------------
static_assertions::assert_not_impl_any!(GcHeap: Send, Sync);
static_assertions::assert_not_impl_any!(Gc<()>: Send, Sync);
static_assertions::assert_not_impl_any!(Local<'static, ()>: Send, Sync);
static_assertions::assert_not_impl_any!(HandleScope: Send, Sync);
