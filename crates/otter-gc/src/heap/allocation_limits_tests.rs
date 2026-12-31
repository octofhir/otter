//! Allocation size boundaries and heap pressure during startup.
//!
//! # Contents
//! - Impossible tails cannot enter any allocation path or run an initializer.
//! - A rooted young chain grows to 64 MiB with major-collection headroom.
//! - Promoted cohorts die before the first natural major, which reclaims them.
//! - Survival scales discretionary headroom without weakening the minimum.
//!
//! # Invariants
//! - Every retained edge is held by the heap's typed isolate roots.
//! - Neither pressure test forces a full collection or changes the default old limit.
//! - Promotion fixtures use real minor evacuation and physical cell bytes.
//!
//! # See also
//! - [`super::GcHeap::seed_initial_old_generation_limit`] owns the one-shot update.

#![forbid(unsafe_code)]

use super::*;
use crate::Gc;
use crate::header::GcHeader;
use crate::test_support::OpaqueLeaf;
use crate::trace::{BodyTracer, SafeTraceable};

const MIB: u64 = 1024 * 1024;
const CELL_BYTES: usize = 8 * 1024;

struct ChainCell {
    next: crate::Gc<ChainCell>,
    marker: u64,
}

impl SafeTraceable for ChainCell {
    const TYPE_TAG: u8 = 0xec;

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.next);
    }
}

#[test]
fn post_sweep_budget_tracks_survival_and_preserves_floor() {
    // Keep the cage ceiling stable throughout the controller samples.
    let _heap = heap();
    let live = 16 * MIB;
    let nursery = 8 * MIB;
    let full = bounded_limit(live, MAX_GROWING_FACTOR, nursery);
    // No previous sample, net growth during sweeping, or no garbage.
    for before in [0, live / 2, live] {
        assert_eq!(
            post_sweep_limit(before, live, MAX_GROWING_FACTOR, nursery),
            full
        );
    }
    let before = 4 * live;
    // One turnover, one quarter of the remaining two, and one quarter
    // of the nursery. Slower allocation still requests its smaller factor.
    assert_eq!(
        post_sweep_limit(before, live, MAX_GROWING_FACTOR, nursery),
        42 * MIB
    );
    assert_eq!(post_sweep_limit(before, live, 1.5, nursery), 26 * MIB);
    assert_eq!(
        post_sweep_limit(before, live, MIN_GROWING_FACTOR, nursery),
        26 * MIB
    );
    assert_eq!(
        post_sweep_limit(before, 0, MAX_GROWING_FACTOR, nursery),
        MIN_OLD_GENERATION_SIZE
    );
}

fn heap() -> GcHeap {
    let mut heap = GcHeap::new().expect("heap");
    heap.set_gc_stress(0, false);
    heap
}

#[derive(Default)]
struct Roots {
    head: Gc<ChainCell>,
    sentinel: Gc<OpaqueLeaf>,
}
impl crate::RootStorage for Roots {
    fn mark(&self, visit: &mut dyn FnMut(crate::GcEdge)) {
        self.head.mark(visit);
        self.sentinel.mark(visit);
    }
    fn relocate(&mut self, pass: &mut crate::RootRelocator<'_>) {
        self.head.relocate_root(pass);
        self.sentinel.relocate_root(pass);
    }
}

fn append(heap: &mut GcHeap, marker: u64) {
    let next = heap.isolate_roots_mut::<Roots>().head;
    let cell = heap
        .alloc_trailing_with_roots(
            ChainCell { next, marker },
            CELL_BYTES - std::mem::size_of::<GcHeader>() - std::mem::size_of::<ChainCell>(),
            &mut |_| {},
        )
        .expect("young chain cell");
    // There is no allocation between the returned cell and its traced slot.
    heap.isolate_roots_mut::<Roots>().head = cell;
}

#[test]
fn bootstrap_live_young_chain_keeps_headroom_through_sixty_four_mib() {
    let mut heap = heap();
    let cells = 64 * MIB / CELL_BYTES as u64;
    let mut seeded_limit = None;
    let mut previous_major = 0;
    let mut previous_major_allocation = None;
    for index in 0..cells {
        append(&mut heap, index);
        if seeded_limit.is_none() && !heap.initial_old_limit_pending {
            seeded_limit = Some(heap.old_generation_limit);
        }
        let majors = heap.gc_stats().gc_cycles;
        if majors != previous_major {
            if let Some(previous) = previous_major_allocation {
                assert!(
                    index > previous + 1,
                    "live growth cannot collect on every allocation"
                );
            }
            assert!(
                heap.old_generation_limit
                    >= heap.old_generation_consumed_bytes() + MINIMUM_ALLOCATION_LIMIT_GROWING_STEP,
                "each successful major grants actual allocation headroom"
            );
            previous_major_allocation = Some(index);
            previous_major = majors;
        }
    }
    assert!(
        heap.gc_stats().minor_gc_cycles > 0,
        "young traffic must seed the limit"
    );
    assert!(seeded_limit.unwrap() < INITIAL_OLD_GENERATION_SIZE);
    assert!(
        (1..8).contains(&heap.gc_stats().gc_cycles),
        "bounded major count for fully live growth"
    );
    let mut cell = heap.isolate_roots::<Roots>().unwrap().head;
    for expected in (0..cells).rev() {
        assert!(!cell.is_null());
        cell = heap.borrow_current(cell).read(|body| {
            assert_eq!(body.marker, expected);
            body.next
        });
    }
    assert!(cell.is_null());
}

#[test]
fn bootstrap_natural_major_reclaims_promoted_garbage_before_ninety_six_mib() {
    let mut heap = heap();
    let sentinel = heap.alloc(OpaqueLeaf { payload: 317 }).unwrap();
    heap.isolate_roots_mut::<Roots>().sentinel = sentinel;
    let mut peak_old = 0;
    'cohorts: for cohort in 0..48 {
        for index in 0..(2 * MIB / CELL_BYTES as u64) {
            append(&mut heap, cohort * 1000 + index);
            peak_old = peak_old.max(heap.old_generation_consumed_bytes());
            if heap.gc_stats().gc_cycles != 0 {
                break 'cohorts;
            }
        }
        // Only promotion is explicit: two real scavenges keep this whole
        // young cohort, then its root is dropped before further traffic.
        heap.collect_minor(crate::EmptyRoots).unwrap();
        heap.collect_minor(crate::EmptyRoots).unwrap();
        peak_old = peak_old.max(heap.old_generation_consumed_bytes());
        heap.isolate_roots_mut::<Roots>().head = Gc::null();
    }
    assert_eq!(
        heap.gc_stats().gc_cycles,
        1,
        "allocation pressure must run the first major"
    );
    assert!(!heap.initial_old_limit_pending);
    assert!(
        peak_old < 96 * MIB,
        "startup cannot retain the old 256 MiB allowance"
    );
    assert!(heap.stats().last_full_reclaimed as u64 >= 8 * MIB);
    let sentinel = heap.isolate_roots::<Roots>().unwrap().sentinel;
    heap.borrow_current(sentinel)
        .read(|body| assert_eq!(body.payload, 317));
}

#[test]
fn bootstrap_explicit_override_survives_first_minor_feedback() {
    let mut heap = heap();
    let override_limit = 64 * MIB;
    heap.set_initial_old_generation_size(override_limit);
    let threshold = heap.concurrent_marking_start;
    let sentinel = heap.alloc(OpaqueLeaf { payload: 719 }).unwrap();
    heap.isolate_roots_mut::<Roots>().sentinel = sentinel;
    let before = heap.isolate_roots::<Roots>().unwrap().sentinel;
    let cycles = heap.gc_cycle_counts();
    heap.collect_minor(crate::EmptyRoots).unwrap();
    assert_eq!(heap.gc_cycle_counts(), (cycles.0 + 1, cycles.1));
    assert_ne!(
        heap.isolate_roots::<Roots>().unwrap().sentinel,
        before,
        "the rooted body really moved"
    );
    assert!(!heap.initial_old_limit_pending);
    assert_eq!(heap.old_generation_limit, override_limit);
    assert_eq!(heap.concurrent_marking_start, threshold);
    let sentinel = heap.isolate_roots::<Roots>().unwrap().sentinel;
    heap.borrow_current(sentinel)
        .read(|body| assert_eq!(body.payload, 719));
}

#[test]
fn oversized_tails_are_rejected_before_publication() {
    let mut heap = heap();
    let leaf = OpaqueLeaf { payload: 12 };
    let before = heap.allocation_counters();
    let fixed = GcHeap::cell_bytes::<OpaqueLeaf>(0);
    let largest = u32::MAX as usize & !(crate::OBJECT_ALIGNMENT - 1);
    assert_eq!(GcHeap::cell_bytes::<OpaqueLeaf>(largest - fixed), largest);
    assert!(GcHeap::cell_bytes::<OpaqueLeaf>(largest - fixed + 1) > largest);
    for extra in [
        largest - fixed + 1,
        u32::MAX as usize,
        usize::MAX - fixed,
        usize::MAX,
    ] {
        let decline = heap.try_place_no_collect(
            leaf,
            extra,
            0,
            |_: &mut OpaqueLeaf, _: crate::InitRead<'_>| panic!("initialized"),
        );
        assert_eq!(decline.unwrap_err().payload, leaf.payload);
        for placement in [crate::SitePlacement::Young(0), crate::SitePlacement::Old] {
            let result = heap.alloc_trailing_at_site_with_roots_initialized(
                leaf,
                extra,
                placement,
                &mut |_| panic!("collected"),
                |_, _| panic!("initialized"),
            );
            assert!(
                matches!(result, Err(crate::OutOfMemory::AllocationTooLarge { requested_bytes, max_bytes }) if requested_bytes > max_bytes && max_bytes == largest as u64)
            );
        }
        assert!(matches!(
            heap.alloc_old_trailing_no_collect(leaf, extra, |_, _| panic!("initialized")),
            Err(crate::OutOfMemory::AllocationTooLarge { .. })
        ));
    }
    assert_eq!(heap.allocation_counters(), before);
}

#[test]
#[should_panic(expected = "cell size overflow")]
fn impossible_group_size_never_wraps_into_a_small_cell() {
    let _ = GcHeap::cell_bytes::<OpaqueLeaf>(usize::MAX);
}
