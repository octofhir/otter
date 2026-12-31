//! Parallel young-generation scavenger.
//!
//! A copying collector over the semispace nursery. Roots and the remembered
//! old parents point into from-space; each from-space target is copied to
//! to-space (or promoted to old space) once, its slot rewritten to the copy,
//! and the copy traced in turn until no from-space target remains reachable.
//! The tracing after the roots runs on the heap's helper threads together
//! with the collecting thread.
//!
//! # Algorithm
//!
//! 1. The collecting thread evacuates every root slot's target. Root
//!    visitors run exactly as they always did, one slot at a time.
//! 2. Every worker — the collecting thread and each helper that joins while
//!    it still works — claims chunks of the remembered old parents (the
//!    old/large objects the write barrier recorded as holding an old→young
//!    edge) and re-traces them, then drains worklists of freshly copied
//!    bodies, tracing each and evacuating its from-space children. A worker
//!    with a long worklist hands half to idle workers; the phase ends when
//!    every joined worker is idle and no work is shared, without waiting for
//!    a helper that has not started.
//! 3. The collecting thread drains deferred thread-local bodies, then
//!    runs the ephemeron fixpoint and rewrites weak
//!    registry slots and owner-held weak observations.
//! 4. Finalize and drop the unforwarded bodies the new space tracks for
//!    reclamation; untracked dead cells are never visited.
//! 5. Flip the survivor pages into from-space, marking their copied prefixes.
//!    The mutator allocates above the last survivor and can reuse the reset
//!    source pages that remain in from-space.
//!
//! # Evacuation
//!
//! A worker claims a from-space cell by setting its forwarded and copying
//! flag bits in one compare-and-swap, copies it, packs the destination into the source header
//! and clears the copying bit with release ordering; a worker that loses the
//! claim waits for that and rewrites its slot to the published copy. Each
//! worker copies into to-space pages it owns exclusively and promotes small
//! cells into old-space linear areas of its own; larger promotions and
//! area refills take the old space's lock. A copied body enters exactly one
//! worklist, so every body is traced by exactly one worker.
//!
//! # Allocation-site feedback
//!
//! Evacuating a cell tagged with an allocation site counts it as found for
//! that site and clears the copy's tag, so a cell is counted once in its life.
//! Each worker counts into its own cache and hands the counts to the shared
//! site records when it finishes; the heap digests them into pretenuring
//! decisions after the flip.
//!
//! # Promotion
//!
//! An object is copied to to-space on its first survival and promoted to
//! old space on its second (the semispace age mark). The to-space pages
//! that received survivors become the next from-space and the mutator keeps
//! bump-allocating above their `age_mark`, so a fresh object never inherits
//! its page's age. Children of remembered old parents and of freshly promoted
//! bodies are promoted at once.
//!
//! A young large cell is never copied. The first visit to reach it clears
//! its young bit in one atomic step and queues it like a promoted copy; the
//! heap then moves its region to the old large object space and releases
//! every young large region no visit reached.
//!
//! # Contents
//!
//! - [`ScavengeStats`] — counters returned by `scavenge`.
//! - [`scavenge`] — the entry point.
//! - [`evacuation`] owns worker reservations, publication and unique scans.
//! - [`PendingTrace`] — one exclusive work item per evacuation winner.
//! - [`NurseryAccess`] — single-use permission to claim a visited target.
//! - [`WeakPhase`] — serial weak resolution after every helper has joined.
//!
//! # Invariants
//!
//! - The evacuation job owns to-space and the promotion allocator until all
//!   helpers join. The collector alone visits roots and resolves weak slots.
//! - Roots and newly copied bodies receive complete strong-slot walks.
//! - Forwarded offsets may be copied freely. A pending payload walk cannot
//!   be duplicated, even when a worker hands off part of its queue.
//! - Remembered old parents may use type-owned mutation ranges, but every
//!   remaining young edge is retained for the following collection.
//! - Promotion space is admitted before the first forwarding write. A failed
//!   preflight makes no forwarding write and publishes no reclamation commit.
//!   The reservation covers every worker's partly used page and linear area.
//! - Exact aligned nursery input equals copied + promoted + reclaimed bytes.
//!   The input byte total uses maintained physical allocation counters; the
//!   promotion page reservation is a separate capacity upper bound.
//! - Helpers copy opaque bytes and only trace registered Send bodies.
//!   A deferred ticket stays unique until the collector consumes it.
//! - Each worker owns its body's fields. Shared handle slots use complete
//!   atomic offsets. A shared property suffix serializes owner and slab
//!   visits with the slab lock. Roots finish before worker dispatch.
//! - Repeated visits observe the same forwarding decision and commit the
//!   complete typed word before the owner releases its borrow.
//!
//! # See also
//!
//! - [`crate::barrier`] — the generational barrier that feeds the
//!   object-granular remembered set this scavenger drains.
//! - [`crate::gc_threads`] — the helper threads.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::compressed::{RawGc, cage_base};
use crate::gc_threads::WorkPool;
use crate::header::{Evacuated, GcHeader};
use crate::heap::PendingRoots;
use crate::oom::OutOfMemory;
use crate::page::{PAGE_HEADER_SIZE, Page, SpaceKind};
use crate::space::OldSpace;
use crate::trace::{EvacuationTarget, TraceTable};
use crate::{RootRelocator, RootStorage, RootTrace};
#[path = "scavenger/evacuation.rs"]
pub(crate) mod evacuation;
use evacuation::{CopyAllocator, PendingTrace};
#[path = "scavenger/scan.rs"]
mod scan;
use scan::WeakPhase;
pub(crate) use scan::{NurseryAccess, ScanGrant, ScanTarget};

/// Stats returned by [`scavenge`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScavengeStats {
    /// Physical aligned cell bytes copied to to-space (not promoted).
    pub copied_bytes: usize,
    /// Physical aligned cell bytes promoted to old-space.
    pub promoted_bytes: usize,
    /// Young large cells promoted in place: their pages join the old large
    /// object space.
    pub promoted_large_bytes: usize,
    /// Physical nursery bytes reclaimed after successful evacuation. The
    /// preflight already totals exact allocated input bytes; copied/promoted
    /// cells retain their aligned header sizes and are deducted once.
    pub reclaimed_bytes: usize,
    /// Slot updates performed.
    pub slot_updates: usize,
    /// Minor-GC pause time in nanoseconds. Populated by the heap
    /// caller around the [`scavenge`] call, not by the scavenge
    /// itself (the pause spans more than the inner work).
    pub minor_pause_ns: u64,
    /// Root slots visited, excluding remembered-parent and copied-body slots.
    pub root_slots_scanned: usize,
    /// Remembered-set entries scanned this scavenge — the count of old/large
    /// parents recorded by the barrier as holding an old→young edge.
    pub dirty_cards_scanned: usize,
    /// Old-space object headers strided to re-derive which object owns an
    /// edge. Holding the parent objects directly keeps this at zero; the
    /// counter exists to prove no per-page header walk remains.
    pub old_headers_walked: usize,
    /// Remembered parents traced to evacuate their young children.
    pub objects_retraced: usize,
    /// Slots visited while tracing remembered parents and freshly promoted bodies.
    pub slots_scanned: usize,
    /// Threads that traced this scavenge, the collecting thread included.
    pub workers: usize,
}

impl ScavengeStats {
    fn absorb(&mut self, other: &Self) {
        self.copied_bytes += other.copied_bytes;
        self.promoted_bytes += other.promoted_bytes;
        self.promoted_large_bytes += other.promoted_large_bytes;
        self.slot_updates += other.slot_updates;
        self.root_slots_scanned += other.root_slots_scanned;
        self.dirty_cards_scanned += other.dirty_cards_scanned;
        self.old_headers_walked += other.old_headers_walked;
        self.objects_retraced += other.objects_retraced;
        self.slots_scanned += other.slots_scanned;
    }
}

/// Nursery input below which the collecting thread traces alone: waking the
/// helpers would cost more than the copying.
const PARALLEL_MIN_NURSERY_BYTES: usize = 1024 * 1024;
/// Promotions at most this large go through a worker's own linear area.
const LAB_OBJECT_MAX: usize = 2048;
/// Bytes one promotion linear area asks the old space for.
const LAB_BYTES: usize = 32 * 1024;
/// Worklist length past which a worker hands half to idle workers.
const SHARE_THRESHOLD: usize = 64;
/// Remembered parents one worker claims at a time.
const REMEMBERED_CHUNK: usize = 32;

/// Returned pages form a prefix, followed by pages available for copying.
/// Moving a page to a worker transfers its exclusive bump cursor. Returning it
/// never grows the original vector or makes that page claimable again.
struct Destinations {
    pages: Vec<Page>,
    returned: usize,
}

impl Destinations {
    fn put(&mut self, page: Page) {
        let last = self.pages.len();
        self.pages.push(page);
        self.pages.swap(self.returned, last);
        self.returned += 1;
    }

    fn take(&mut self) -> Option<Page> {
        if self.pages.len() == self.returned {
            None
        } else {
            self.pages.pop()
        }
    }
}

/// State shared only for the duration of the evacuation pause.
struct Shared {
    verify: bool,
    /// An old-generation marking cycle is active: promoted copies are born
    /// gray and listed for the marker.
    marking: bool,
    trace_table: Arc<TraceTable>,
    to_pages: Mutex<Destinations>,
    old_space: Mutex<OldSpace>,
    remembered: Vec<RawGc>,
    next_remembered: AtomicUsize,
    sites: Arc<crate::pretenuring::SiteDirectory>,
    pool: WorkPool<PendingTrace>,
    /// What each helper hands back when its part ends.
    finished: Mutex<Vec<WorkerOutput>>,
}

impl Shared {
    fn old_space(&self) -> MutexGuard<'_, OldSpace> {
        self.old_space
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn remembered_exhausted(&self) -> bool {
        self.next_remembered.load(Ordering::Relaxed) >= self.remembered.len()
    }
}

/// Gray promotions from one joined worker. Only the scavenger constructs
/// a batch, after promotion has installed the mark on each live cell.
pub(crate) struct GrayPromotions(Vec<crate::trace::Gray>);

impl GrayPromotions {
    pub(crate) fn into_entries(self) -> Vec<crate::trace::Gray> {
        self.0
    }
}

/// What a worker leaves behind for the collecting thread to merge.
struct WorkerOutput {
    deferred: Option<scan::Deferred>,
    remembered: Vec<RawGc>,
    promoted_gray: Vec<crate::trace::Gray>,
    stats: ScavengeStats,
}

/// One thread's part of a scavenge.
struct Worker<'s> {
    deferred: Option<scan::Deferred>,
    shared: &'s Shared,
    local: Vec<PendingTrace>,
    copies: CopyAllocator,
    /// Old/large parents found still pointing young.
    remembered: Vec<RawGc>,
    /// Copies promoted gray during a marking cycle.
    promoted_gray: Vec<crate::trace::Gray>,
    stats: ScavengeStats,
    /// Allocation-site found counts not yet in the shared records.
    found: crate::pretenuring::LocalFound,
}

/// Per-walk policy. A weak value in an old table may remain young and
/// re-dirty its owner. Strong children of promoted parents promote too.
#[derive(Clone, Copy)]
enum Parent<'a> {
    Root,
    Young(HeaderPin<'a>),
    Old(HeaderPin<'a>),
    WeakOld(HeaderPin<'a>),
}

impl<'a> Parent<'a> {
    fn header(self) -> Option<HeaderPin<'a>> {
        match self {
            Self::Root => None,
            Self::Young(h) | Self::Old(h) | Self::WeakOld(h) => Some(h),
        }
    }
}

use crate::page::HeaderPin;
use crate::trace::RelocationSlot;
const _: () = assert!(size_of::<Parent<'_>>() == 8);

/// One exclusive cleanup pass between joining workers and flipping spaces.
pub(super) struct JoinedNursery<'a> {
    new_space: &'a mut crate::space::NewSpace,
    trace_table: &'a TraceTable,
    hosts: &'a mut crate::host_refs::HostRefTable,
}

impl<'a> JoinedNursery<'a> {
    pub(super) fn into_parts(
        self,
    ) -> (
        &'a mut crate::space::NewSpace,
        &'a TraceTable,
        &'a mut crate::host_refs::HostRefTable,
    ) {
        (self.new_space, self.trace_table, self.hosts)
    }
}

/// Consume one exclusive pause. All spaces, roots, hooks and the marker
/// belong to this same heap. Pending allocation roots are lent synchronously
/// before helper dispatch. Failed admission leaves every root untouched.
pub(super) fn scavenge(
    pause: super::minor::MinorPause<'_>,
    visit_roots: &mut PendingRoots<'_>,
) -> Result<ScavengeStats, OutOfMemory> {
    let heap = pause.into_heap();
    let new_space = &mut heap.new_space;
    let old_space = &mut heap.old_space;
    let trace_table = &heap.trace_table;
    let threads = &mut heap.gc_threads;
    let remembered_parents = &mut heap.remembered_parents;
    let sites = &mut heap.allocation_sites;
    let mut marker = heap.marking.is_marking().then_some(&mut heap.marking);
    let tables = &mut heap.ephemerons;
    let (active_pages, allocated_nursery_bytes) =
        new_space
            .from_pages()
            .iter()
            .fold((0usize, 0usize), |(pages, bytes), page| {
                let allocated = page.header().allocated_bytes();
                (pages + usize::from(allocated != 0), bytes + allocated)
            });
    let workers = if allocated_nursery_bytes >= PARALLEL_MIN_NURSERY_BYTES {
        threads.workers()
    } else {
        1
    };
    // Reserve every page promotion/fallback can need before forwarding the
    // first object. After a forwarding write, cage exhaustion cannot be
    // reported safely because roots and semispaces would already be partially
    // rewritten.
    //
    // Every nursery object is at most half a page. First-fit packing therefore
    // uses at most twice the number of source pages: at most one destination
    // page can finish half-empty. Pages selected by age (or all active pages
    // when a remembered parent can reach any nursery page) need that 2× bound
    // in old space. Non-promoted pages use to-space first; reserve only their
    // possible overflow beyond the existing to-space page count. Each worker
    // can leave one more to-space page and one linear area partly used.
    let promotion_pages = if remembered_parents.is_empty() {
        new_space
            .from_pages()
            .iter()
            .filter(|page| {
                page.header().allocated_bytes() != 0 && page.header().age_mark() > PAGE_HEADER_SIZE
            })
            .count()
    } else {
        active_pages
    };
    let copy_pages = active_pages.saturating_sub(promotion_pages);
    let copy_overflow = copy_pages
        .saturating_mul(2)
        .saturating_add(workers)
        .saturating_sub(new_space.to_pages().len());
    let reserve_count = promotion_pages
        .saturating_mul(2)
        .saturating_add(copy_overflow)
        .saturating_add(workers);
    old_space.reserve_promotion_pages(
        reserve_count,
        allocated_nursery_bytes.saturating_add(workers.saturating_mul(2 * LAB_BYTES)),
    )?;

    // Snapshot the remembered parents recorded by the mutator since the last
    // scavenge, then leave the live buffer empty so `remember` can re-fill it
    // with the parents that still hold an old→young edge after this scavenge
    // — the card model's "snapshot dirty cards, clear them, re-dirty
    // survivors", object-granular and find-cost-free.
    let snapshot_remembered: Vec<RawGc> = std::mem::take(remembered_parents);
    let (main_output, helper_outputs) = crate::gc_threads::abort_on_panic(|| {
        let shared = Shared {
            verify: gc_verify_enabled(),
            marking: marker.is_some(),
            trace_table: Arc::clone(trace_table),
            to_pages: Mutex::new(Destinations {
                pages: std::mem::take(new_space.to_pages_mut()),
                returned: 0,
            }),
            old_space: Mutex::new(std::mem::take(old_space)),
            remembered: snapshot_remembered,
            next_remembered: AtomicUsize::new(0),
            sites: sites.directory(),
            pool: WorkPool::new(),
            finished: Mutex::new(Vec::new()),
        };
        let mut evacuate = |shared: &Shared, helper: Option<Arc<Shared>>| {
            let mut main = Worker::new(shared, None);

            // 1) Visit all roots before dispatching helpers.
            let mut root = |slot: RelocationSlot<'_>| {
                main.visit(slot, Parent::Root);
            };
            {
                let mut cells =
                    |cell: &std::cell::Cell<RawGc>| root(RelocationSlot::compressed(cell));
                let mut pass = RootRelocator::new(&mut cells);
                heap.handle_stack.relocate(&mut pass);
                if let Some(roots) = heap.isolate_roots.as_deref_mut() {
                    roots.relocate(&mut pass);
                }
                heap.frame_root_providers.relocate(&mut pass);
                heap.extra_roots.for_each_unique(|source| {
                    source.trace_extra_roots(&mut RootTrace::Relocate(RootRelocator::new(
                        &mut cells,
                    )));
                });
            }
            visit_roots(&mut crate::trace::body_tracer(&mut root));

            // 2–3) The helper join transfers the main worker and its remaining
            // allocation buffers to the serial fixpoint, before any recycling.
            WeakPhase::join(main, helper, threads).finish(tables, &mut |resolve| {
                if let Some(roots) = &heap.isolate_roots {
                    roots.process_weak(resolve);
                }
                heap.extra_roots
                    .for_each_unique(|source| source.process_weak(resolve));
            })
        };
        // A serial minor collection keeps the job on the stack.
        let (shared, main_output) = if workers > 1 {
            let shared = Arc::new(shared);
            let output = evacuate(&shared, Some(Arc::clone(&shared)));
            (
                Arc::into_inner(shared).expect("all evacuation helpers joined"),
                output,
            )
        } else {
            let output = evacuate(&shared, None);
            (shared, output)
        };
        *old_space = shared
            .old_space
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        *new_space.to_pages_mut() = shared
            .to_pages
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .pages;
        let helper_outputs = shared
            .finished
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        // All tickets have drained. Reuse the snapshot allocation when
        // redirtying surviving parents instead of rebuilding it each pause.
        *remembered_parents = shared.remembered;
        remembered_parents.clear();
        (main_output, helper_outputs)
    });
    let mut stats = ScavengeStats {
        workers: 1 + helper_outputs.len(),
        ..ScavengeStats::default()
    };
    for output in std::iter::once(main_output).chain(helper_outputs) {
        remembered_parents.extend(output.remembered);
        if let Some(marker) = marker.as_deref_mut() {
            marker.accept_promotions(GrayPromotions(output.promoted_gray));
        }
        stats.absorb(&output.stats);
    }

    // 4) The last worker has joined. Consume the source cleanup list
    // while every forwarding header is still pinned.
    JoinedNursery {
        new_space,
        trace_table,
        hosts: &mut heap.host_refs,
    }
    .finish_cleanup();

    // 5) Flip the survivor pages. The preflight's allocated-byte total is the exact
    // physical input, not the larger page-capacity reservation bound. Every
    // survivor contributes its aligned header size to exactly one counter.
    new_space.flip();
    let retained_nursery_bytes = stats.copied_bytes.saturating_add(stats.promoted_bytes);
    debug_assert!(retained_nursery_bytes <= allocated_nursery_bytes);
    stats.reclaimed_bytes = allocated_nursery_bytes.saturating_sub(retained_nursery_bytes);

    Ok(stats)
}

/// `OTTER_GC_VERIFY=1` turns on per-slot scavenge validation: every child a
/// slot points at is sanity-checked (plausible header size / non-zero type tag)
/// and every corrupt one is reported with the slot's provenance — in-cage
/// (an object field) vs out-of-cage (a root: register stack, anchor stack,
/// handle scope) — plus its parent. A diagnostic for use-after-move / dangling
/// root regressions; off by default (one relaxed atomic load per slot when on).
#[inline]
pub(crate) fn gc_verify_enabled() -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    static STATE: AtomicU8 = AtomicU8::new(0); // 0 = unknown, 1 = off, 2 = on
    match STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = std::env::var_os("OTTER_GC_VERIFY").is_some_and(|v| v != "0");
            STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// Report a slot whose target is not a plausible live object. See
/// [`gc_verify_enabled`]. Never mutates heap state — pure diagnostic.
#[cold]
fn verify_child_slot(
    table: &TraceTable,
    slot: usize,
    raw: u32,
    header: &GcHeader,
    parent_header: Option<HeaderPin<'_>>,
) {
    let (size, tag) = (header.size_bytes(), header.type_tag());
    if table.header_could_be_live(raw, size, tag) {
        return; // plausible object
    }
    let slot_off = slot.wrapping_sub(cage_base() as usize);
    let region = if slot_off < (1usize << 32) {
        "object-field (in-cage)"
    } else {
        "root (out-of-cage: register/anchor/handle stack)"
    };
    let (parent_offset, parent_size, parent_tag) = parent_header.map_or((0, 0, 0), |parent| {
        (
            parent.raw().offset(),
            parent.header().size_bytes(),
            parent.header().type_tag(),
        )
    });
    let parent_slot = parent_header.map_or(String::new(), |parent| {
        format!(
            " slot_in_parent={}",
            slot.wrapping_sub(std::ptr::from_ref(parent.header()).addr())
        )
    });
    eprintln!(
        "OTTER_GC_VERIFY: corrupt slot -> raw_offset={raw:#x} target_size={size} target_tag={tag} \
         slot={slot:#x} region={region} parent_offset={parent_offset:#x} \
         parent_size={parent_size} parent_tag={parent_tag}{parent_slot}"
    );
    if std::env::var_os("OTTER_GC_VERIFY_BT").is_some() {
        eprintln!("{}", std::backtrace::Backtrace::force_capture());
    }
}

impl<'s> Worker<'s> {
    fn new(shared: &'s Shared, deferred: Option<scan::Deferred>) -> Self {
        Self {
            deferred,
            shared,
            local: Vec::new(),
            copies: CopyAllocator::default(),
            remembered: Vec::new(),
            promoted_gray: Vec::new(),
            stats: ScavengeStats::default(),
            found: crate::pretenuring::LocalFound::new(),
        }
    }

    /// Give the unused linear area back and hand over what this worker found.
    fn finish(mut self) -> WorkerOutput {
        self.copies.finish(self.shared);
        self.found.flush(&self.shared.sites);
        WorkerOutput {
            deferred: self.deferred,
            remembered: std::mem::take(&mut self.remembered),
            promoted_gray: std::mem::take(&mut self.promoted_gray),
            stats: self.stats,
        }
    }

    /// Only the worker tracing a parent records it. Revisit the parent
    /// rather than retaining a slot that may live in movable side storage.
    #[cold]
    fn remember(&mut self, parent: HeaderPin<'_>) {
        let header = parent.header();
        if !header.is_remembered() {
            header.set_remembered();
            self.remembered.push(parent.raw());
        }
    }

    /// Trace every queued copy, every remembered parent and every chunk other
    /// workers share until all workers run dry. Each worker belongs to
    /// the stopped scavenge that owns its queues and remembered snapshot.
    fn drain(&mut self) {
        loop {
            while let Some(entry) = self.local.pop() {
                self.trace_copy(entry);
                if self.local.len() > SHARE_THRESHOLD
                    && self.shared.pool.has_idle()
                    && self.next_parallel()
                {
                    self.share();
                }
            }
            if self.trace_next_remembered() {
                continue;
            }
            let shared = self.shared;
            match shared.pool.take(|| shared.remembered_exhausted()) {
                Some(chunk) => self.local = chunk,
                None => return,
            }
        }
    }

    /// After join the collector alone drains deferred and ephemeron work.
    fn drain_local(&mut self) {
        while let Some(entry) = self.local.pop() {
            self.trace_copy(entry);
        }
    }

    /// Transfer half the tickets without shifting the retained prefix.
    fn share(&mut self) {
        let chunk = self.local.split_off(self.local.len().div_ceil(2));
        self.shared.pool.share(chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compressed::{Cage, RawGc};
    use crate::header::{GcHeader, HEADER_SIZE};
    use crate::page::{Page, SpaceKind};

    #[test]
    fn local_copies_and_remembered_parents_trace_on_the_collector() {
        use crate::{
            BodyTracer, EmptyRoots, Gc, GcHeap, HandleScope, SafeTraceable,
            test_support::OpaqueLeaf,
        };
        use std::thread::{ThreadId, current};

        struct Local {
            owner: ThreadId,
            child: Gc<OpaqueLeaf>,
        }
        static_assertions::assert_not_impl_any!(Local: Send);
        impl SafeTraceable for Local {
            const TYPE_TAG: u8 = 0x99;
            fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
                assert_eq!(self.owner, current().id());
                visitor.handle(&mut self.child);
            }
        }

        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        heap.new_space = crate::space::NewSpace::new(16).unwrap();
        let scope = HandleScope::new(heap.handle_stack());
        let mut roots = Vec::new();
        for payload in 0..2048 {
            let child = heap.alloc(OpaqueLeaf { payload }).unwrap();
            let node = Local {
                owner: current().id(),
                child,
            };
            let root = if payload % 2 == 0 {
                scope.local(
                    heap.alloc_trailing_with_roots(node, 1024, &mut |_| {})
                        .unwrap(),
                )
            } else {
                scope.alloc_old(&mut heap, node).unwrap()
            };
            roots.push(root);
        }
        heap.collect_minor(EmptyRoots).unwrap();
        // Every child and half the parents move. Verification can perform
        // extra read-only walks without producing any more updates.
        assert_eq!(heap.stats().last_scavenge.slot_updates, roots.len() * 3 / 2);
        assert_eq!(heap.stats().last_scavenge.objects_retraced, roots.len() / 2);
        for (index, root) in roots.iter().enumerate() {
            let child = heap.borrow_current(root.read(&heap, |node| node.child));
            assert_eq!(child.read(|v| v.payload), index as u64);
        }
    }

    #[test]
    fn invalid_extent_is_rejected_before_claiming_the_source() {
        Cage::ensure_default().unwrap();
        let mut page = Page::new(SpaceKind::NewFrom).unwrap();
        let raw = RawGc(page.bump_alloc(16).unwrap());
        let page = page.header();
        for (size, minimum) in [
            (HEADER_SIZE as u32, HEADER_SIZE),
            (16, 24),
            (17, HEADER_SIZE),
            (u32::MAX, HEADER_SIZE),
        ] {
            let header = GcHeader::new_young(9, size);
            let flags = header.diagnostic_flags();
            let result = std::panic::catch_unwind(|| {
                let _ = header.claim_copy(page, raw, minimum);
            });
            assert!(result.is_err());
            assert_eq!(header.diagnostic_flags(), flags);
        }
    }

    #[test]
    fn returned_pages_stay_out_of_the_copy_pool_until_flip() {
        Cage::ensure_default().expect("cage");
        let mut pool = Destinations {
            pages: (0..4)
                .map(|_| Page::new(SpaceKind::NewTo).unwrap())
                .collect(),
            returned: 0,
        };
        let mut original: Vec<_> = pool.pages.iter().map(Page::cage_offset).collect();
        let first = pool.take().unwrap();
        let second = pool.take().unwrap();
        let offset = second.cage_offset();
        pool.put(second);
        let third = pool.take().unwrap();
        pool.put(first);
        let fourth = pool.take().unwrap();
        assert!(pool.take().is_none());
        pool.put(fourth);
        pool.put(third);
        assert!(pool.take().is_none());
        assert_eq!(pool.pages[0].cage_offset(), offset);
        let mut restored: Vec<_> = pool.pages.iter().map(Page::cage_offset).collect();
        original.sort_unstable();
        restored.sort_unstable();
        assert_eq!(restored, original);
    }
}
