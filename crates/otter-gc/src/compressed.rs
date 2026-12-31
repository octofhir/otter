//! Pointer compression: the heap cage and 32-bit `Gc<T>` handles.
//!
//! Every page allocation in the GC is carved from a process-global
//! virtual cage. All GC pointers are 32-bit offsets relative to the
//! cage base, decompressed to a real `*mut u8` via
//! `cage_base + offset`. This halves heap-pointer footprint vs. raw
//! 64-bit pointers.
//!
//! # Contents
//!
//! - [`Gc<T>`] — opaque 32-bit compressed pointer, `repr(transparent)`.
//! - [`SharedHandle`] stores a typed edge shared by multiple root or body visits.
//! - [`RawGc`] — typeless slot value (`u32`), used by trace
//!   functions that walk slots polymorphically.
//! - [`init_cage_with_size`] — debug-only init API: tests/benches
//!   override the default cage size before any heap is created.
//! - [`Cage`] — process-global cage owning the 4 GiB virtual region,
//!   the page free-list and the pool of released pages still committed.
//! - [`age_retained_pages`] / [`release_retained_pages`] — give pooled
//!   pages' memory back once they sit unused, or at once.
//! - [`ReservedPage`] owns a nonempty run through reservation and use.
//! - [`discard`] — typed physical release and pooled-page bitmaps.
//!
//! # Invariants
//!
//! - Every [`ReservedPage`] lies entirely in the cage. Its start and
//!   every object offset remain representable in 32 bits.
//! - `Gc::null()` has offset 0; offset 0 corresponds to the cage's
//!   first byte which is reserved (page 0 is never handed out as a
//!   valid GC page).
//! - The cage is initialised at most once per process; subsequent
//!   `init_cage_with_size` calls return [`CageError::AlreadyInit`].
//! - Page allocation is serialized across heaps. The reservation never grows
//!   after publication and owns all bytes until process exit.
//! - A released page keeps its memory and its stale bytes until it is
//!   reused or aged out: [`crate::page::Page`] rewrites every header
//!   field on reuse and every allocator initializes each byte it hands
//!   out, so nothing reads a page's prior contents. A pooled page left
//!   unused across a whole aging window is remapped, which releases its
//!   memory and leaves it reading as zero.
//!
//! # See also
//!
//! - GC architecture plan §1.2 NF9 (pointer-compression invariants),
//!   §2.3 ("Pointer compression — add in Phase 1").

use std::marker::PhantomData;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::page::PAGE_SIZE;

mod claim;
pub(crate) use claim::ReservedPage;
pub(crate) mod discard;
mod reservation;

/// Default cage size when [`init_cage_with_size`] has not been
/// called: 2 GiB on 64-bit hosts.
///
/// Production embedders that want the full 4 GiB cage
/// must call `init_cage_with_size(4 * 1024 * 1024 * 1024)` before
/// the first [`crate::heap::GcHeap::new`].
pub const DEFAULT_CAGE_SIZE_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// Maximum cage size — the compressed-pointer cap. `Gc<T>` is a
/// `u32`, so the cage cannot exceed `u32::MAX + 1` bytes.
pub const MAX_CAGE_SIZE_BYTES: usize = 1usize << 32;

/// Cage-base alignment: 4 GiB (`1 << 32`).
///
/// The base is aligned so that `cage_base & 0xFFFF_FFFF == 0`. With a
/// cage no larger than [`MAX_CAGE_SIZE_BYTES`], every in-cage address
/// is then `cage_base | offset` with the 32-bit offset occupying the
/// low word verbatim. That is the load-bearing property of the
/// pointer-cheap value encoding: a heap pointer stored as a full
/// `cage_base + offset` address carries its compressed offset in its
/// own low 32 bits, so the moving collector can still rewrite that
/// 4-byte offset in place during relocation (the high half is the
/// constant cage prefix) while the interpreter dereferences the full
/// address with no unmask. See `otter_vm::value`.
pub const CAGE_ALIGN_BYTES: usize = 1usize << 32;

/// Process-global cage base (null before init). Stored as
/// `AtomicPtr<u8>` rather than `AtomicUsize` so cage offsets can
/// be decompressed via `cage_base().add(offset)` — pointer
/// arithmetic that preserves provenance through Stacked /
/// Tree Borrows. The matching `Release` store happens inside
/// [`Cage::ensure_inner`].
pub(crate) static CAGE_BASE: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

/// Process-global cage size in bytes (zero before init).
pub(crate) static CAGE_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Errors produced by cage initialisation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CageError {
    /// `init_cage_with_size` was called after the cage had already
    /// been initialised. Cage initialisation is one-shot per
    /// process.
    #[error("cage already initialised")]
    AlreadyInit,

    /// Requested cage size is zero, exceeds [`MAX_CAGE_SIZE_BYTES`],
    /// or is not a multiple of [`PAGE_SIZE`].
    #[error(
        "invalid cage size: {0} bytes (must be a non-zero multiple of PAGE_SIZE ≤ MAX_CAGE_SIZE_BYTES)"
    )]
    InvalidSize(usize),

    /// The host could not reserve an addressable, aligned cage.
    #[error("cage allocation failed")]
    AllocFailed,
}

/// Initialise the process-global cage with the given size in
/// bytes. Must be called before the first [`crate::heap::GcHeap::new`];
/// returns [`CageError::AlreadyInit`] otherwise.
///
/// # Errors
///
/// - [`CageError::InvalidSize`] — size is zero, not a multiple of
///   [`PAGE_SIZE`], or exceeds [`MAX_CAGE_SIZE_BYTES`].
/// - [`CageError::AlreadyInit`] — the cage has already been set up
///   (by a prior `init_cage_with_size` call or by an implicit
///   default-size init from `GcHeap::new`).
/// - [`CageError::AllocFailed`] — no aligned virtual mapping was available.
pub fn init_cage_with_size(size_bytes: usize) -> Result<(), CageError> {
    if size_bytes == 0 || size_bytes > MAX_CAGE_SIZE_BYTES || !size_bytes.is_multiple_of(PAGE_SIZE)
    {
        return Err(CageError::InvalidSize(size_bytes));
    }
    Cage::ensure_with_size(size_bytes)
}

/// Returns the cage base pointer. Returns `null_mut()` before the
/// cage has been initialised.
///
/// Every decompression reads it, so the load is `Relaxed`: a plain load
/// rather than an ordering one on the hottest path of the VM. That is
/// enough because the base is written once, inside
/// [`Cage::ensure_inner`] under the cage mutex, before any page exists.
/// Whoever holds a compressed offset reached it through a heap whose
/// pages came out of that mutex after the store, so the store happens
/// before this load and coherence makes the load see it.
///
/// Decompression of a `Gc<T>` offset goes through
/// `cage_base().add(offset as usize)` so pointer provenance is
/// preserved (Stacked / Tree Borrows clean).
#[inline]
pub fn cage_base() -> *mut u8 {
    CAGE_BASE.load(Ordering::Relaxed)
}

/// Compatibility helper: returns the cage base address as a
/// `usize` for callers that want to compare against a raw
/// pointer cast. Avoid using this for decompression — call
/// [`cage_base`] and arithmetic instead so provenance is
/// preserved.
#[inline]
pub fn cage_base_addr() -> usize {
    cage_base() as usize
}

/// Returns the cage size in bytes. Zero before initialisation.
#[inline]
pub fn cage_size() -> usize {
    CAGE_SIZE.load(Ordering::Acquire)
}

/// Process-global cage occupancy snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CageStats {
    /// Cage size in bytes.
    pub size_bytes: usize,
    /// Total page slots in the cage, including reserved page 0.
    pub total_pages: u32,
    /// Page slots currently on the cage free-list.
    pub free_pages: usize,
    /// Page slots currently owned by GC heaps.
    pub allocated_pages: usize,
    /// Free page slots whose memory is still committed for reuse.
    pub retained_pages: usize,
}

/// Return cage occupancy diagnostics after initialisation.
#[inline]
#[must_use]
pub fn cage_stats() -> Option<CageStats> {
    Cage::stats()
}

/// Normal aging window below the burst trim threshold. A page pooled
/// just after an aging step is released between one and two windows later.
const RETAINED_PAGE_WINDOW: Duration = Duration::from_secs(8);

/// Age the pool of released pages at `now`: once a window has passed since
/// the previous step, every page pooled before that step and still unused
/// is released. Collections also trim large bursts before the deadline
/// on hosts with page discard support.
pub fn age_retained_pages(now: Instant) {
    let mut guard = CAGE_GUARD.lock().expect("cage mutex poisoned");
    if let Some(cage) = guard.as_mut() {
        cage.age_retained(now);
    }
}

/// Release the memory of every pooled page at once, as a collection that
/// gives back unused physical memory does.
pub fn release_retained_pages() {
    let mut guard = CAGE_GUARD.lock().expect("cage mutex poisoned");
    if let Some(cage) = guard.as_mut() {
        cage.release_retained::<false>();
    }
}

// ---------------------------------------------------------------------------
// Gc<T>
// ---------------------------------------------------------------------------

/// A 32-bit compressed pointer to a `T`-typed object on the GC heap.
///
/// `Gc<T>(0)` is the null offset; valid `Gc<T>` values point at a
/// [`crate::header::GcHeader`] plus payload inside the cage.
///
/// # Layout
///
/// `#[repr(transparent)]` over `u32`. `size_of::<Gc<T>>() == 4` —
/// typed heap edges use this form. Tagged VM values retain their full
/// eight-byte representation.
///
/// The type is invariant because a handle can grant mutable access.
/// Even two static function types related by subtyping must stay distinct.
///
/// ```compile_fail
/// use otter_gc::Gc;
/// fn change_type(gc: Gc<fn(&u8)>) -> Gc<fn(&'static u8)> {
///     gc
/// }
/// ```
#[repr(transparent)]
pub struct Gc<T: ?Sized> {
    raw: RawGc,
    _marker: PhantomData<*mut T>,
}

static_assertions::assert_eq_size!(Gc<()>, u32);

/// A strong field that can be visited through more than one owner.
/// Workers can independently observe the same old offset, but the forwarding
/// claim selects a single destination. Atomic access covers the complete slot.
/// The handle remains isolate-local and does not register itself as a root.
#[repr(transparent)]
pub struct SharedHandle<T: ?Sized> {
    offset: AtomicU32,
    _marker: PhantomData<*mut T>,
}

static_assertions::assert_eq_size!(SharedHandle<()>, u32);
static_assertions::assert_not_impl_any!(SharedHandle<()>: Send, Sync);

impl<T: ?Sized> SharedHandle<T> {
    /// Initialize an unpublished shared edge from a current handle.
    pub const fn new(handle: Gc<T>) -> Self {
        Self {
            offset: AtomicU32::new(handle.offset()),
            _marker: PhantomData,
        }
    }

    /// Reload the current typed edge after a possible collection.
    #[must_use]
    #[inline]
    pub fn get(&self) -> Gc<T> {
        Gc {
            raw: RawGc(self.offset.load(Ordering::Relaxed)),
            _marker: PhantomData,
        }
    }

    /// Replace the edge under mutator ownership. A published heap field
    /// requires a write barrier on every owner of this slot.
    #[inline]
    pub fn set(&self, handle: Gc<T>) {
        self.offset.store(handle.offset(), Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn trace(&self, visitor: &mut crate::BodyTracer<'_>) {
        let raw = self.get().raw();
        if !raw.is_null() {
            let (_, after) = visitor.visit_offset::<false>(self.offset.as_ptr().addr(), raw);
            if after != raw {
                self.offset.store(after.offset(), Ordering::Relaxed);
            }
        }
    }
}

impl<T: crate::heap::DensePayload> Gc<T> {
    /// Trimming consumes the unique owner grant and publishes the new
    /// header before handing its typed edge back to the mutator.
    #[inline]
    pub(crate) fn from_trim(trim: crate::heap::PrefixTrim<'_, T>) -> Self {
        Self {
            raw: trim.commit(),
            _marker: PhantomData,
        }
    }
}

impl<T: crate::SafeTraceable> Gc<T> {
    /// Only completed installation can publish a newly allocated handle.
    #[inline(always)]
    pub(crate) fn from_installed(
        slot: &crate::page::Installed<'_, T, impl crate::heap::TailSlot>,
    ) -> Self {
        Self {
            raw: RawGc(slot.offset()),
            _marker: PhantomData,
        }
    }

    /// A tag alone is insufficient: two heaps can register different Rust
    /// types at the same index. Always pair the tag with its own registry.
    #[inline]
    pub(crate) fn from_heap(heap: &crate::GcHeap, raw: RawGc) -> Option<Self> {
        if !heap.trace_table().registered_as::<T>() || heap.raw_type_tag(raw)? != T::TYPE_TAG {
            return None;
        }
        Some(Self {
            raw,
            _marker: PhantomData,
        })
    }

    /// The stopped walk already proved ownership and liveness. Use its
    /// borrowed registration without searching the heap's pages again.
    #[inline]
    pub(crate) fn from_live(body: crate::LivePayload<'_>) -> Option<Self> {
        body.is::<T>().then(|| Self {
            raw: body.raw(),
            _marker: PhantomData,
        })
    }
}

impl<T: ?Sized> Gc<T> {
    /// A local can only reload its own typed slot while the stack is live.
    #[inline]
    pub(crate) fn from_local(local: &crate::handle::Local<'_, T>) -> Self {
        Self {
            raw: local.raw(),
            _marker: PhantomData,
        }
    }

    /// A session root can only reload the type published at allocation.
    #[inline]
    pub(crate) fn from_session_root<'iso>(
        root: &crate::Root<'iso, T>,
        _session: &crate::GcSession<'iso, '_>,
    ) -> Self
    where
        T: Sized + crate::SafeTraceable,
    {
        Self {
            raw: root.raw(),
            _marker: PhantomData,
        }
    }

    /// The live observation fixes both the payload type and the session
    /// that may turn it back into a strong root.
    #[inline]
    pub(crate) fn from_session_weak<'iso>(
        weak: &crate::Weak<'iso, T>,
        _session: &crate::GcSession<'iso, '_>,
    ) -> Option<Self>
    where
        T: Sized + crate::SafeTraceable,
    {
        Some(Self {
            raw: weak.target()?,
            _marker: PhantomData,
        })
    }

    /// The null offset. Native address calculations preserve null.
    #[inline]
    pub const fn null() -> Self {
        Self {
            raw: RawGc::NULL,
            _marker: PhantomData,
        }
    }

    /// Returns the raw 32-bit offset.
    #[inline]
    pub const fn offset(self) -> u32 {
        self.raw.offset()
    }

    /// Returns true iff this is the null pointer.
    #[inline]
    pub const fn is_null(self) -> bool {
        self.raw.is_null()
    }

    /// Keep a strong, traceable handle without a readable payload type.
    /// A copied offset alone cannot authorize header access.
    ///
    /// ```compile_fail,E0599
    /// fn inspect(saved: otter_gc::Gc<()>) {
    ///     let _ = saved.header_type_tag();
    /// }
    /// ```
    #[inline]
    #[must_use]
    pub const fn erase(self) -> Gc<()> {
        Gc {
            raw: self.raw,
            _marker: PhantomData,
        }
    }

    /// Type-erases `self` into the collector backend slot type.
    ///
    /// Normal contributor code must not persist or inspect this
    /// value. It exists for audited VM adapter layers and the
    /// collector's own root/trace walkers.
    #[doc(hidden)]
    #[inline]
    pub const fn raw(self) -> RawGc {
        self.raw
    }

    /// Trace the private compressed field under an exclusive owner borrow.
    #[inline]
    pub(crate) fn trace_slot(&mut self, visitor: &mut crate::BodyTracer<'_>) {
        visitor.exclusive_offset(&mut self.raw);
    }

    /// Update a strong root in place without exposing its storage or type
    /// to the nursery worker. Null handles do not represent edges.
    #[inline]
    pub fn relocate_root(&mut self, relocator: &mut crate::RootRelocator<'_>) {
        if let Some(edge) = crate::GcEdge::from_gc(*self) {
            self.raw = RawGc(relocator.forward(edge));
        }
    }

    /// Reinterprets a raw offset as `Gc<T>`.
    ///
    /// # Safety
    ///
    /// `offset` must either be zero or point at a header for an
    /// object of type `T` (or a layout-compatible supertype). The
    /// caller is responsible for ensuring this — `Gc<T>` is by
    /// construction unsound if used with the wrong `T`.
    #[inline]
    #[cfg_attr(
        not(test),
        expect(unsafe_code, reason = "the caller guarantees a current typed offset")
    )]
    pub const unsafe fn from_offset(offset: u32) -> Self {
        Self {
            raw: RawGc(offset),
            _marker: PhantomData,
        }
    }

    /// Decompresses to a raw header pointer.
    ///
    /// Returns `core::ptr::null_mut()` if `self.is_null()`.
    /// Otherwise the result is `cage_base.add(offset)`. The
    /// caller must not dereference the result before the cage
    /// is initialised. Uses pointer arithmetic (not int math)
    /// so provenance flows through Stacked / Tree Borrows.
    #[inline]
    pub fn as_header_ptr(self) -> *mut crate::header::GcHeader {
        self.raw().as_header_ptr()
    }
}

impl<T: ?Sized> Clone for Gc<T> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized> Copy for Gc<T> {}

impl<T: ?Sized> Default for Gc<T> {
    #[inline]
    fn default() -> Self {
        Self::null()
    }
}

impl<T: ?Sized> PartialEq for Gc<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
}

impl<T: ?Sized> Eq for Gc<T> {}

impl<T: ?Sized> std::fmt::Debug for Gc<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Gc<{}>(0x{:08x})",
            std::any::type_name::<T>(),
            self.raw.offset()
        )
    }
}

impl<T: ?Sized> std::hash::Hash for Gc<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.raw.hash(state);
    }
}

// ---------------------------------------------------------------------------
// RawGc
// ---------------------------------------------------------------------------

/// Type-erased compressed pointer. `repr(transparent)` over `u32`.
///
/// Used inside trace functions which walk slot pointers without
/// knowing the element type, and in the marker / scavenger
/// worklists (which only ever read the `GcHeader`).
#[doc(hidden)]
#[repr(transparent)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct RawGc(pub(crate) u32);

impl RawGc {
    /// Preserve a resolved weak target without a claim about its payload.
    pub(crate) const fn erase(self) -> Gc<()> {
        Gc {
            raw: self,
            _marker: PhantomData,
        }
    }

    /// Numeric offset for encoding and diagnostics. An integer alone cannot
    /// establish a live handle.
    #[inline]
    pub const fn offset(self) -> u32 {
        self.0
    }

    /// The null offset.
    pub const NULL: Self = Self(0);

    /// Returns true iff this is the null offset.
    #[inline]
    pub const fn is_null(self) -> bool {
        self.0 == 0
    }

    /// Decompresses to a raw header pointer; null offsets map to
    /// `core::ptr::null_mut()`. Uses pointer arithmetic so
    /// provenance is preserved.
    #[inline]
    pub fn as_header_ptr(self) -> *mut crate::header::GcHeader {
        if self.0 == 0 {
            return core::ptr::null_mut();
        }
        let base = cage_base();
        debug_assert!(!base.is_null());
        base.wrapping_add(self.0 as usize).cast()
    }

    /// Reinterprets `self` as `Gc<T>`.
    ///
    /// # Safety
    ///
    /// The caller must ensure the offset references an object of
    /// type `T` (or a layout-compatible supertype).
    #[inline]
    #[cfg_attr(
        not(test),
        expect(unsafe_code, reason = "the caller certifies the erased payload type")
    )]
    pub const unsafe fn cast<T: ?Sized>(self) -> Gc<T> {
        Gc {
            raw: self,
            _marker: PhantomData,
        }
    }
}

/// One compressed weak observation shared with generated code. Generated
/// writers must publish a heap-issued offset or zero. The owner must resolve
/// or clear it before the collector can recycle its target.
#[repr(transparent)]
#[derive(Default, Debug)]
pub struct AtomicWeakSlot(std::sync::atomic::AtomicU32);

impl AtomicWeakSlot {
    /// Read the current observation during stopped weak processing.
    pub fn load(&self) -> RawGc {
        RawGc(self.0.load(Ordering::Relaxed))
    }

    /// Publish a resolved target or null.
    pub fn store(&self, raw: RawGc) {
        self.0.store(raw.offset(), Ordering::Relaxed);
    }
}

impl std::fmt::Debug for RawGc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RawGc(0x{:08x})", self.0)
    }
}

const _: () = assert!(std::mem::size_of::<Gc<()>>() == 4, "Gc<T> must be 4 bytes");
const _: () = assert!(std::mem::size_of::<RawGc>() == 4, "RawGc must be 4 bytes");

// ---------------------------------------------------------------------------
// Cage
// ---------------------------------------------------------------------------

/// Process-global state guarding the cage allocation and the
/// page free-list. The mutex is taken on page alloc / free only;
/// hot-path bump alloc inside a page does not touch it.
pub(crate) struct Cage {
    /// Fixed, aligned backing storage. Only the published base is shared.
    reservation: reservation::Reservation,
    /// Released page runs, keyed by first index and coalesced with their
    /// neighbours on release. A run list rather than a list of loose
    /// indices because a body larger than one page needs consecutive
    /// pages: with loose indices, freed space could never satisfy a
    /// multi-page request again once the fresh tail ran out.
    free_runs: std::collections::BTreeMap<u32, u32>,
    /// Bump cursor over never-used pages. Page 0 is reserved so `Gc<T>(0)`
    /// stays null, so this starts at 1; released pages come back through
    /// [`ReservedPage`] on drop into `free_runs` instead.
    next_fresh: u32,
    /// Free pages whose memory is still committed, one bit per page: a
    /// single-page request takes one of these before anything else, so
    /// reuse neither faults memory in nor costs a system call.
    retained: Vec<discard::PoolWord>,
    /// Set bits in `retained`.
    retained_count: u32,
    /// When the next aging step is due; `None` while the pool is empty.
    next_aging: Option<Instant>,
}

static CAGE_GUARD: Mutex<Option<Cage>> = Mutex::new(None);

#[cfg(test)]
pub(crate) static CAGE_TEST_LOCK: Mutex<()> = Mutex::new(());

impl Cage {
    /// Ensure the cage has been initialised at the default size.
    /// No-op if it is already up.
    pub(crate) fn ensure_default() -> Result<(), CageError> {
        Self::ensure_inner(DEFAULT_CAGE_SIZE_BYTES, false)
    }

    /// Initialise the cage at the explicit size, failing if it
    /// has already been brought up.
    pub(crate) fn ensure_with_size(size_bytes: usize) -> Result<(), CageError> {
        Self::ensure_inner(size_bytes, true)
    }

    fn ensure_inner(size_bytes: usize, strict: bool) -> Result<(), CageError> {
        if size_bytes == 0
            || size_bytes > MAX_CAGE_SIZE_BYTES
            || !size_bytes.is_multiple_of(PAGE_SIZE)
        {
            return Err(CageError::InvalidSize(size_bytes));
        }
        let mut guard = CAGE_GUARD.lock().expect("cage mutex poisoned");
        if guard.is_some() {
            if strict {
                return Err(CageError::AlreadyInit);
            }
            return Ok(());
        }
        let mut cage = Self::new(size_bytes)?;
        let ptr = cage.reservation.base_ptr();
        CAGE_BASE.store(ptr, Ordering::Release);
        CAGE_SIZE.store(cage.reservation.size_bytes(), Ordering::Release);
        *guard = Some(cage);
        Ok(())
    }

    fn new(size_bytes: usize) -> Result<Self, CageError> {
        Ok(Self::from_reservation(reservation::Reservation::new(
            size_bytes,
        )?))
    }

    fn from_reservation(reservation: reservation::Reservation) -> Self {
        Self {
            reservation,
            free_runs: std::collections::BTreeMap::new(),
            // Page 0 is reserved so that Gc<T>(0) stays null.
            next_fresh: 1,
            retained: Vec::new(),
            retained_count: 0,
            next_aging: None,
        }
    }

    /// Pages available to hand out: released runs plus the untouched tail.
    fn available_pages(&self) -> usize {
        self.free_runs.values().map(|&n| n as usize).sum::<usize>()
            + (self.reservation.page_count() - self.next_fresh) as usize
    }

    /// The run map owns allocation state. Retained bits only select a
    /// candidate for reuse or discard and cannot authorize either.
    fn free_run_containing(&self, index: u32) -> Option<std::ops::Range<u32>> {
        let (&start, &len) = self.free_runs.range(..=index).next_back()?;
        let end = start.checked_add(len)?;
        (index < end).then_some(start..end)
    }

    /// Take `count` consecutive pages: one page from the retained pool
    /// when it holds any, else a released run, else the untouched tail.
    /// First fit: runs are few, and a best-fit scan would cost more than
    /// the fragmentation it saves.
    fn take_run(&mut self, count: u32) -> Option<u32> {
        if count == 1
            && let Some(index) = self.first_retained()
        {
            let run = self
                .free_run_containing(index)
                .expect("a retained page lies in a free run");
            self.free_runs.remove(&run.start);
            if index > run.start {
                self.free_runs.insert(run.start, index - run.start);
            }
            if run.end > index + 1 {
                self.free_runs.insert(index + 1, run.end - index - 1);
            }
            self.claim_retained(index, 1);
            return Some(index);
        }
        if let Some((&start, &len)) = self.free_runs.iter().find(|entry| *entry.1 >= count) {
            self.free_runs.remove(&start);
            if len > count {
                self.free_runs.insert(start + count, len - count);
            }
            self.claim_retained(start, count);
            return Some(start);
        }
        let end = self.next_fresh.checked_add(count)?;
        if end > self.reservation.page_count() {
            return None;
        }
        let first = self.next_fresh;
        // Reserve both generations of pool bits before handing out a
        // fresh page. A page return never has to grow the bitmap.
        let words = (end as usize).div_ceil(64);
        if words > self.retained.len() {
            self.retained.resize(words, discard::PoolWord::default());
        }
        self.next_fresh = end;
        Some(first)
    }

    /// Merge with neighbouring free runs before publishing retention bits.
    fn merge_free_run(&mut self, start: u32, count: u32) {
        // One descending search finds both possible neighbours. A run
        // beginning before end must stop at or before start. Check this
        // before changing either the map or its reuse bits.
        let end = start + count;
        let mut neighbours = self.free_runs.range_mut(..=end).rev().peekable();
        let right = neighbours
            .next_if(|(at, _)| **at == end)
            .map_or(0, |(_, n)| *n);
        let mut extended = false;
        if let Some((&base, len)) = neighbours.next() {
            let limit = base + *len;
            assert!(limit <= start, "overlapping page release");
            if limit == start {
                *len += count + right;
                extended = true;
            }
        }
        if right != 0 {
            self.free_runs.remove(&end);
        }
        if !extended {
            self.free_runs.insert(start, count + right);
        }
    }

    /// Whether the page at cage offset `offset` is free: in a released run
    /// or the untouched tail.
    #[cfg(test)]
    pub(crate) fn is_free_page(offset: u32) -> bool {
        let guard = CAGE_GUARD.lock().expect("cage mutex poisoned");
        let cage = guard.as_ref().expect("cage not initialised");
        let index = offset / PAGE_SIZE as u32;
        index >= cage.next_fresh || cage.free_run_containing(index).is_some()
    }

    pub(crate) fn stats() -> Option<CageStats> {
        let guard = CAGE_GUARD.lock().expect("cage mutex poisoned");
        guard.as_ref().map(|c| {
            let page_count = c.reservation.page_count();
            let free_pages = c.available_pages();
            let reserved_pages = usize::from(page_count > 0);
            let allocated_pages = (page_count as usize)
                .saturating_sub(free_pages)
                .saturating_sub(reserved_pages);
            CageStats {
                size_bytes: c.reservation.size_bytes(),
                total_pages: page_count,
                free_pages,
                allocated_pages,
                retained_pages: c.retained_count as usize,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![forbid(unsafe_code)]

    use super::*;

    /// Force the cage up at default size for the unit test below.
    /// Module-level integration tests in `tests/*.rs` may call
    /// [`init_cage_with_size`] explicitly first.
    fn ensure_cage() {
        let _ = Cage::ensure_default();
    }

    #[test]
    fn gc_null_is_zero() {
        let g: Gc<u32> = Gc::null();
        assert_eq!(g.offset(), 0);
        assert!(g.is_null());
    }

    #[test]
    fn gc_size_is_4_bytes() {
        assert_eq!(std::mem::size_of::<Gc<u32>>(), 4);
        assert_eq!(std::mem::size_of::<Gc<[u8; 1024]>>(), 4);
    }

    #[test]
    fn cage_initialises_and_hands_out_pages() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        ensure_cage();
        let p1 = ReservedPage::spanning(1).expect("page 1");
        let p2 = ReservedPage::spanning(1).expect("page 2");
        assert_ne!(p1.cage_offset(), p2.cage_offset());
        assert!(p1.cage_offset() >= PAGE_SIZE as u32);
        assert!(p2.cage_offset() >= PAGE_SIZE as u32);
        assert!(ReservedPage::spanning(0).is_none());
        assert!(ReservedPage::spanning(1 + u16::MAX as u32).is_none());
        assert!(ReservedPage::spanning(2 + u16::MAX as u32).is_none());
        assert!(ReservedPage::reserve_many(usize::MAX).is_none());
    }

    #[test]
    fn overlapping_returns_do_not_partially_release_pages() {
        let mut cage = Cage::new(8 * PAGE_SIZE).unwrap();
        assert_eq!(cage.take_run(7), Some(1));
        cage.release_run(3, 2);
        cage.release_run(6, 1);
        for (start, count) in [(2, 2), (3, 2), (4, 2), (2, 4)] {
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    cage.release_run(start, count);
                }))
                .is_err()
            );
            assert_eq!(cage.available_pages(), 3);
            assert_eq!(cage.retained_count, 3);
        }
        cage.release_run(5, 1);
        assert_eq!(cage.take_run(4), Some(3));
    }

    #[test]
    fn aging_skips_reused_pages_across_bitmap_words() {
        let mut cage = Cage::new(132 * PAGE_SIZE).unwrap();
        assert_eq!(cage.take_run(131), Some(1));
        cage.release_run(62, 68);
        let now = Instant::now();
        cage.age_retained(now);
        cage.age_retained(now + RETAINED_PAGE_WINDOW);
        // Reuse and release one page between aging passes. Its previous
        // occupancy must not make the new run eligible for early release.
        let prefix = cage.take_run(2).unwrap();
        assert_eq!(prefix, 62);
        let reused = cage.take_run(1).unwrap();
        assert_eq!(reused, 64);
        cage.release_run(reused, 1);
        cage.age_retained(now + RETAINED_PAGE_WINDOW * 2);
        assert_eq!(cage.retained_count, 1);
        assert_eq!(cage.next_released::<false>(0), Some(64));
        cage.release_retained::<false>();
        assert_eq!(cage.retained_count, 0);
        assert!(cage.next_aging.is_none());
    }

    #[test]
    fn adjacent_releases_restore_the_entire_run() {
        let mut cage = Cage::new(7 * PAGE_SIZE).unwrap();
        let first = cage.take_run(1).unwrap();
        let middle = cage.take_run(3).unwrap();
        let last = cage.take_run(2).unwrap();
        assert!(cage.take_run(1).is_none());
        cage.release_run(first, 1);
        cage.release_run(last, 2);
        cage.release_run(middle, 3);
        assert_eq!(cage.take_run(6), Some(first));
        assert_eq!(cage.available_pages(), 0);
    }

    #[test]
    fn released_pages_are_reused_committed_and_age_out() {
        let mut cage = Cage::from_reservation(reservation::Reservation::for_pool_test(8));
        let pages: Vec<u32> = (0..3).map(|_| cage.take_run(1).expect("page")).collect();
        assert_eq!(pages, [1, 2, 3]);
        for &page in &pages {
            cage.reservation.test_page(page).fill(0xa5);
        }
        cage.release_run(2, 1);
        // A single page comes back from the pool with its memory.
        assert_eq!(cage.take_run(1), Some(2));
        assert!(cage.reservation.test_page(2).iter().all(|&b| b == 0xa5));
        assert_eq!(cage.retained_count, 0);

        cage.release_run(2, 2);
        let start = Instant::now();
        cage.age_retained(start);
        cage.age_retained(start + RETAINED_PAGE_WINDOW);
        // The first step only ages what the pool held.
        assert_eq!(cage.retained_count, 2);
        assert!(cage.reservation.test_page(3).iter().all(|&b| b == 0xa5));
        cage.age_retained(start + RETAINED_PAGE_WINDOW * 2);
        assert_eq!(cage.retained_count, 0);
        assert!(cage.next_aging.is_none());
        #[cfg(unix)]
        for page in [2, 3] {
            assert!(cage.reservation.test_page(page).iter().all(|&b| b == 0));
        }
        // A run taken across retained pages leaves none of them pooled.
        cage.release_run(1, 1);
        assert_eq!(cage.take_run(3), Some(1));
        assert_eq!(cage.retained_count, 0);
    }

    #[test]
    fn invalid_cage_size_rejected() {
        assert!(matches!(
            init_cage_with_size(0),
            Err(CageError::InvalidSize(0))
        ));
        assert!(matches!(
            init_cage_with_size(PAGE_SIZE - 1),
            Err(CageError::InvalidSize(_))
        ));
    }
}
