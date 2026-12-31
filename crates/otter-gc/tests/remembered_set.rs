//! Object-granular remembered set: an old → young pointer survives a
//! scavenge because the write barrier records the **parent object** in
//! the per-isolate store buffer, even when no other root references the
//! young child. The parent's `FLAG_REMEMBERED` bit is set by the barrier
//! and cleared by the scavenge that consumes the buffer; it is re-set
//! while the edge stays old → young and clears once the child promotes.
//!
//! Also covers the malloc-owned-slot shape: a traced slot living behind a
//! `Box` (outside the parent's heap cell) must still cause the parent to
//! be remembered. The remembered entry is the parent object, never the
//! slot, so off-page/exotic slots need no in-cage address — the scavenge
//! re-traces the whole parent and reaches the boxed slot through the
//! refreshed slab base.

#![forbid(unsafe_code)]

use otter_gc::SharedHandle;
use otter_gc::raw::LocalTransfer as _;
use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, HandleScope};
use std::rc::Rc;

struct Box1 {
    child: Gc<Box1>,
}

impl SafeTraceable for Box1 {
    const TYPE_TAG: u8 = 0x60;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.child);
    }
}

/// Parent whose traced slot lives in malloc memory (behind a `Box`),
/// mirroring VM bodies like a parked frame's boxed register file.
struct BoxedSlot {
    child: Box<Gc<Box1>>,
}

impl SafeTraceable for BoxedSlot {
    const TYPE_TAG: u8 = 0x61;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.child);
    }
}

#[test]
fn old_to_young_pointer_survives_via_remembered_set() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Box1>();

    // Allocate parent, promote it to old by running two
    // scavenges with it rooted.
    let parent_scope = HandleScope::new(heap.handle_stack());
    let parent;
    {
        let scope = otter_gc::EscapableHandleScope::new(&parent_scope);
        let local = scope.alloc(&mut heap, Box1 { child: Gc::null() }).unwrap();
        heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
        heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
        assert!(!local.borrow(&heap).is_young());
        parent = scope.escape(&local);
        let child = scope.alloc(&mut heap, Box1 { child: Gc::null() }).unwrap();
        assert!(child.borrow(&heap).is_young());
        local.store_field(&mut heap, &child, otter_gc::gc_field!(Box1, child));
        assert!(local.borrow(&heap).is_remembered());
    }
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    let child = parent.read(&heap, |body| body.child);
    assert_eq!(heap.debug_header_tag(child), Some(Box1::TYPE_TAG));
    assert_eq!(
        parent.borrow(&heap).is_remembered(),
        heap.in_young_region(child.raw())
    );
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    let promoted = parent.read(&heap, |body| body.child);
    assert_eq!(heap.debug_header_tag(promoted), Some(Box1::TYPE_TAG));
    assert!(!heap.in_young_region(promoted.raw()));
    assert!(!parent.borrow(&heap).is_remembered());
}

#[test]
fn old_to_young_pointer_behind_boxed_slot_survives_scavenge() {
    let mut heap = GcHeap::new().unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let parent;
    {
        let inner = otter_gc::EscapableHandleScope::new(&scope);
        let rooted = inner.alloc(&mut heap, Box1 { child: Gc::null() }).unwrap();
        assert!(rooted.borrow(&heap).is_young());
        // The initial allocation must barrier the off-page edge on its own.
        let mut slot = Box::new(Gc::null());
        rooted.store_into(&heap, &mut slot);
        let owner = inner
            .alloc_old(&mut heap, BoxedSlot { child: slot })
            .unwrap();
        assert!(!owner.borrow(&heap).is_young());
        assert!(owner.borrow(&heap).is_remembered());
        parent = inner.escape(&owner);
    }
    // Dirty retracing promotes this child immediately, even though the
    // actual slot is outside the page containing the remembered owner.
    for _ in 0..2 {
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        let child = parent.read(&heap, |body| *body.child);
        assert_eq!(heap.debug_header_tag(child), Some(Box1::TYPE_TAG));
        assert!(!heap.in_young_region(child.raw()));
        assert!(!parent.borrow(&heap).is_remembered());
    }
    // Updating the same off-page field must remember the owner again.
    {
        let inner = HandleScope::new(heap.handle_stack());
        let next = inner.alloc(&mut heap, Box1 { child: Gc::null() }).unwrap();
        parent.store_field(&mut heap, &next, otter_gc::gc_field!(BoxedSlot, child));
        assert!(parent.borrow(&heap).is_remembered());
    }
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    let child = parent.read(&heap, |body| *body.child);
    assert_eq!(heap.debug_header_tag(child), Some(Box1::TYPE_TAG));
}

#[test]
fn old_slot_already_rewritten_to_to_space_re_remembers_parent() {
    // The provider and the parent visit the same mutable slot in successive
    // phases. The provider never takes a reference into the moving heap.
    struct SharedSlot(Rc<SharedHandle<Box1>>);
    impl SafeTraceable for SharedSlot {
        const TYPE_TAG: u8 = 0x62;
        fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
            visitor.handle_shared(&self.0);
        }
    }
    let mut heap = GcHeap::new().unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let slot = Rc::new(SharedHandle::new(Gc::null()));
    // Span several remembered chunks so different workers can encounter
    // the same physical edge while every parent still needs its own decision.
    let parents: Vec<_> = (0..96)
        .map(|_| {
            scope
                .alloc_old(&mut heap, SharedSlot(slot.clone()))
                .unwrap()
        })
        .collect();
    let child = heap.alloc(Box1 { child: Gc::null() }).unwrap();
    assert!(heap.in_young_region(child.raw()));
    slot.set(child);
    for parent in &parents {
        heap.write_barrier(parent.for_store(&heap), child);
    }
    heap.collect_minor_with_roots(&mut |visitor| visitor.handle_shared(&slot))
        .unwrap();
    assert!(heap.in_young_region(slot.get().raw()));
    assert!(
        parents
            .iter()
            .all(|parent| parent.borrow(&heap).is_remembered())
    );
    heap.collect_minor(otter_gc::EmptyRoots).unwrap();
    assert_eq!(heap.debug_header_tag(slot.get()), Some(Box1::TYPE_TAG));
}

#[test]
fn failed_root_checks_leave_the_field_and_remembered_set_untouched() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let mut heap = GcHeap::new().unwrap();
    let scope = HandleScope::new(heap.handle_stack());
    let parent = scope
        .alloc_old(&mut heap, Box1 { child: Gc::null() })
        .unwrap();
    let mut other = GcHeap::new().unwrap();
    let foreign_scope = HandleScope::new(other.handle_stack());
    let foreign = foreign_scope
        .alloc(&mut other, Box1 { child: Gc::null() })
        .unwrap();
    let failed = catch_unwind(AssertUnwindSafe(|| {
        parent.store_field(&mut heap, &foreign, otter_gc::gc_field!(Box1, child));
    }))
    .unwrap_err();
    assert_eq!(failed.downcast_ref::<&str>(), Some(&"foreign handle scope"));
    assert!(parent.read(&heap, |body| body.child.is_null()));
    assert!(!parent.borrow(&heap).is_remembered());
}

#[test]
fn optional_store_reloads_both_moved_roots_and_clears_on_null() {
    struct Parent(Option<Gc<Box1>>);
    impl SafeTraceable for Parent {
        const TYPE_TAG: u8 = 0x63;
        fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
            if let Some(child) = &mut self.0 {
                visitor.handle(child);
            }
        }
    }
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let owner = scope.alloc(&mut heap, Parent(None)).unwrap();
    {
        let inner = HandleScope::new(heap.handle_stack());
        let source = inner.alloc(&mut heap, Box1 { child: Gc::null() }).unwrap();
        let before = source.borrow(&heap).offset();
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        owner.store_optional(&mut heap, &source, otter_gc::gc_field!(Parent, 0));
        assert_ne!(
            owner.read(&heap, |parent| parent.0.unwrap().offset()),
            before
        );
    }
    heap.collect_full(&mut |_| {}).unwrap();
    let child = owner.read(&heap, |parent| parent.0.unwrap());
    assert_eq!(heap.debug_header_tag(child), Some(Box1::TYPE_TAG));
    owner.store_optional(&mut heap, &scope.null(), otter_gc::gc_field!(Parent, 0));
    assert!(owner.read(&heap, |parent| parent.0.is_none()));
}
