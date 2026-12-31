//! Fault injection for remembered-edge verification and shared-slot coverage.
//!
//! # Contents
//! - A live incoming owner makes a deliberately unbarriered edge fatal.
//! - Recording the barrier repairs the edge before actual nursery movement.
//! - Unreferenced garbage is filtered before its stale child is dereferenced.
//! - Remembered and young owners cover slots in another old storage cell.
//! - Unreferenced bodies still receive both complete verification traces.
//!
//! # Invariants
//! - Faults are injected without a safepoint, into test-owned old bodies.
//! - Explicit scopes root every value used across a real collection.
//! - Direct verifier calls avoid process-wide environment changes.
//!
//! # See also
//! - [`super::GcHeap::verify_remembered_complete`] owns the checked contract.

use super::*;
use crate::HandleScope;
use crate::test_support::{OpaqueLeaf, OpaquePair};

fn heap() -> GcHeap {
    let mut heap = GcHeap::new().expect("heap");
    heap.set_gc_stress(0, false);
    heap
}

fn empty_pair() -> OpaquePair {
    OpaquePair {
        first: crate::Gc::null(),
        second: crate::Gc::null(),
    }
}

#[test]
fn a_heap_referenced_missing_barrier_is_fatal_and_can_be_repaired_before_gc() {
    let mut heap = heap();
    let scope = HandleScope::new(heap.handle_stack());
    let parent = scope.local(heap.alloc_old(empty_pair()).unwrap());
    let owner = scope.local(
        heap.alloc_old(OpaquePair {
            first: parent.raw().erase(),
            second: crate::Gc::null(),
        })
        .unwrap(),
    );
    let child = scope.local(heap.alloc(OpaqueLeaf { payload: 719 }).unwrap());
    // Deliberately omit the barrier, then repair the fault before moving.
    parent
        .borrow_mut(&mut heap)
        .edit::<false, _>(|pair| pair.first = child.raw().erase());
    assert!(!parent.borrow(&heap).inspect(GcHeader::is_remembered));
    assert!(child.borrow(&heap).is_young());
    let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        heap.verify_remembered_complete();
    }));
    let message = rejected.expect_err("a verifier miss must stop before nursery movement");
    let text = message
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| message.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        text.contains("GC remembered-set verification failed"),
        "{text}"
    );
    heap.write_barrier(parent.load(&heap), child.load(&heap));
    heap.verify_remembered_complete();
    let before = child.raw().offset();
    let cycles = heap.gc_cycle_counts();
    heap.collect_minor_with_roots(&mut |_| {})
        .expect("real nursery movement");
    assert_ne!(child.raw().offset(), before);
    assert_eq!(heap.gc_cycle_counts().0, cycles.0 + 1);
    owner.read(&heap, |pair| assert_eq!(pair.first.raw(), parent.raw()));
    parent.read(&heap, |pair| assert_eq!(pair.first.raw(), child.raw()));
    child.read(&heap, |leaf| assert_eq!(leaf.payload, 719));
}

#[test]
fn unreferenced_old_garbage_is_filtered_before_reading_its_stale_child() {
    let mut heap = heap();
    let garbage = heap.alloc_old(empty_pair()).unwrap();
    // The body is test-owned and no collection runs. This deliberately
    // stale, non-null offset must never be dereferenced: no heap edge names the
    // garbage holder, matching the verifier's existing garbage exclusion.
    let stale = RawGc((crate::compressed::cage_size() - crate::page::PAGE_SIZE) as u32);
    heap.edit_current::<false, _, _>(garbage, |pair| pair.first = stale.erase());
    heap.verify_remembered_complete();
}

struct SharedPair {
    pair: crate::Gc<OpaquePair>,
}

impl SafeTraceable for SharedPair {
    const TYPE_TAG: u8 = 0xef;

    fn trace_slots_safe(&mut self, visitor: &mut crate::BodyTracer<'_>) {
        visitor.handle(&mut self.pair);
        // SAFETY: the owned pair was forwarded above before the walk
        // reaches its out-of-line slot.
        unsafe {
            let body = self
                .pair
                .as_header_ptr()
                .cast::<u8>()
                .add(std::mem::size_of::<GcHeader>())
                .cast::<OpaquePair>();
            visitor.nullable_slot(&mut (*body).first);
        }
    }
}

#[test]
fn remembered_or_young_owners_cover_shared_old_storage_slots() {
    for old_owner in [true, false] {
        let mut heap = heap();
        let storage = heap.alloc_old(empty_pair()).unwrap();
        let owner = SharedPair { pair: storage };
        let owner = if old_owner {
            heap.alloc_old(owner)
        } else {
            heap.alloc(owner)
        }
        .unwrap();
        let child = heap.alloc(OpaqueLeaf { payload: 817 }).unwrap();
        heap.edit_current::<false, _, _>(storage, |pair| pair.first = child.raw().erase());
        if old_owner {
            heap.write_barrier(owner, child);
        }
        assert!(
            !heap
                .borrow_current(storage)
                .inspect(GcHeader::is_remembered)
        );
        assert!(heap.borrow_current(child).is_young());
        let owner = heap.borrow_current(owner);
        assert_eq!(owner.is_young(), !old_owner);
        assert_eq!(owner.inspect(GcHeader::is_remembered), old_owner);
        heap.verify_remembered_complete();
        heap.borrow_current(storage)
            .read(|pair| assert_eq!(pair.first.raw(), child.raw()));
    }
}

struct CountedReference {
    child: crate::Gc<()>,
    traces: usize,
}

impl SafeTraceable for CountedReference {
    const TYPE_TAG: u8 = 0xee;

    fn trace_slots_safe(&mut self, visitor: &mut crate::BodyTracer<'_>) {
        self.traces += 1;
        visitor.nullable_slot(&mut self.child);
    }
}

#[test]
fn unreferenced_bodies_still_receive_both_complete_verification_walks() {
    let mut heap = heap();
    let garbage = heap
        .alloc_old(CountedReference {
            child: crate::Gc::null(),
            traces: 0,
        })
        .unwrap();
    // A missing incoming owner must filter this stale child without skipping
    // either body trace. No code may dereference the injected offset.
    heap.edit_current::<false, _, _>(garbage, |body| {
        body.traces = 0;
        body.child =
            RawGc((crate::compressed::cage_size() - crate::page::PAGE_SIZE) as u32).erase();
    });
    heap.verify_remembered_complete();
    heap.borrow_current(garbage)
        .read(|body| assert_eq!(body.traces, 2));
}

#[test]
fn root_publication_rejects_foreign_and_evacuated_edges_before_push() {
    let mut owner = heap();
    let mut other = heap();
    let scope = HandleScope::new(owner.handle_stack());
    let foreign = HandleScope::new(other.handle_stack());
    let saved = owner.alloc(OpaqueLeaf { payload: 17 }).unwrap();
    let outside = other.alloc(OpaqueLeaf { payload: 23 }).unwrap();
    let live = owner.init_read().root_current(&scope, saved);
    owner.collect_minor_with_roots(&mut |_| {}).unwrap();
    let current = live.load(&owner);
    assert_ne!(current.raw(), saved.raw());
    for (destination, edge) in [(&scope, saved), (&scope, outside), (&foreign, current)] {
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                owner.init_read().root_current(destination, edge);
            }))
            .is_err()
        );
    }
    assert_eq!(owner.handle_stack().len(), 1);
    assert_eq!(other.handle_stack().len(), 0);
    assert_eq!(live.read(&owner, |body| body.payload), 17);
}
