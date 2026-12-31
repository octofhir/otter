//! Sweep-time finalize dispatch: register a [`SafeFinalize`] body,
//! drop the only strong root, force a full GC, and assert the
//! finalize wrapper fires before the body's storage is reclaimed.

use std::sync::atomic::{AtomicU32, Ordering};

use otter_gc::BodyTracer;
use otter_gc::{GcHeap, HandleScope, SafeFinalize, SafeTraceable};

static FINALIZE_COUNT_REGISTERED: AtomicU32 = AtomicU32::new(0);
static FINALIZE_COUNT_UNREGISTERED: AtomicU32 = AtomicU32::new(0);
static FINALIZE_COUNT_YOUNG: AtomicU32 = AtomicU32::new(0);

const FINALIZER_REGISTERED_TYPE_TAG: u8 = 0xE2;
const FINALIZER_UNREGISTERED_TYPE_TAG: u8 = 0xE3;
const FINALIZER_YOUNG_TYPE_TAG: u8 = 0xE4;

struct RegisteredFinalizerBody(#[allow(dead_code)] u64);

impl SafeTraceable for RegisteredFinalizerBody {
    const TYPE_TAG: u8 = FINALIZER_REGISTERED_TYPE_TAG;

    fn trace_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

impl SafeFinalize for RegisteredFinalizerBody {
    fn finalize_safe(&mut self) {
        FINALIZE_COUNT_REGISTERED.fetch_add(1, Ordering::SeqCst);
    }
}

struct UnregisteredFinalizerBody(#[allow(dead_code)] u64);

impl SafeTraceable for UnregisteredFinalizerBody {
    const TYPE_TAG: u8 = FINALIZER_UNREGISTERED_TYPE_TAG;

    fn trace_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

impl SafeFinalize for UnregisteredFinalizerBody {
    fn finalize_safe(&mut self) {
        FINALIZE_COUNT_UNREGISTERED.fetch_add(1, Ordering::SeqCst);
    }
}

struct YoungFinalizerBody(#[allow(dead_code)] u64);

impl SafeTraceable for YoungFinalizerBody {
    const TYPE_TAG: u8 = FINALIZER_YOUNG_TYPE_TAG;

    fn trace_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

impl SafeFinalize for YoungFinalizerBody {
    fn finalize_safe(&mut self) {
        FINALIZE_COUNT_YOUNG.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn sweep_invokes_safe_finalize_for_dead_bodies() {
    FINALIZE_COUNT_REGISTERED.store(0, Ordering::SeqCst);

    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<RegisteredFinalizerBody>();
    heap.register_finalize::<RegisteredFinalizerBody>();

    let scope = HandleScope::new(heap.handle_stack());
    let _root = scope
        .alloc_old(&mut heap, RegisteredFinalizerBody(0))
        .unwrap();
    // Two adjacent dead cells between roots become one interior filler.
    heap.alloc_old(RegisteredFinalizerBody(1)).unwrap();
    heap.alloc_old(RegisteredFinalizerBody(2)).unwrap();
    let _last = scope
        .alloc_old(&mut heap, RegisteredFinalizerBody(3))
        .unwrap();

    heap.collect_full(&mut |_| {}).expect("full GC");
    assert_eq!(FINALIZE_COUNT_REGISTERED.load(Ordering::SeqCst), 2);

    heap.collect_full(&mut |_| {}).expect("rescan filler");
    assert_eq!(FINALIZE_COUNT_REGISTERED.load(Ordering::SeqCst), 2);
}

#[test]
fn unregistered_body_skips_finalize_dispatch() {
    // Same body type as above, but allocated through a fresh heap
    // that never calls `register_finalize`. The sweep walks the
    // dead body and reclaims storage without invoking `finalize`.
    FINALIZE_COUNT_UNREGISTERED.store(0, Ordering::SeqCst);

    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<UnregisteredFinalizerBody>();
    // intentionally no
    // `register_finalize::<UnregisteredFinalizerBody>()`

    let _dead = heap.alloc_old(UnregisteredFinalizerBody(0)).unwrap();
    heap.collect_full(&mut |_| {}).expect("full GC");

    assert_eq!(
        FINALIZE_COUNT_UNREGISTERED.load(Ordering::SeqCst),
        0,
        "unregistered finalize must not fire",
    );
}

#[test]
fn scavenge_invokes_safe_finalize_for_dead_young_bodies() {
    FINALIZE_COUNT_YOUNG.store(0, Ordering::SeqCst);

    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<YoungFinalizerBody>();
    heap.register_finalize::<YoungFinalizerBody>();
    let _dead = heap.alloc(YoungFinalizerBody(0)).unwrap();

    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");

    assert_eq!(FINALIZE_COUNT_YOUNG.load(Ordering::SeqCst), 1);
}
