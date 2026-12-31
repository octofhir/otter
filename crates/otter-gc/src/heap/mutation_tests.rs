//! Trusted multi-field writes during marking and unwinding.
//!
//! # Contents
//! Relayout recovery and compound insertion barriers.
//!
//! # Invariants
//! Only the engine write capability may edit an entire traced body.
//! Incoming edges must be recorded even when the installer panics.
//!
//! # See also
//! [super::publication].

use crate::raw::LocalTransfer as _;
use crate::{BodyTracer, Gc, GcHeap, HandleScope, MarkColor, SafeTraceable};

struct Cell {
    next: Gc<Cell>,
}

impl SafeTraceable for Cell {
    const TYPE_TAG: u8 = 0xB1;
    const LAYOUT_LOCKED: bool = true;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.next);
    }
}

// Mark preparation may scavenge. Find the white fixture after the
// transition and keep it unrooted until the actual insertion.
fn white_sibling(heap: &GcHeap, other: Gc<Cell>) -> crate::Observed<Cell> {
    let mut found = None;
    heap.for_each_live_body(|_, body| {
        if body.raw() != other.raw()
            && !heap.is_marked(body.raw())
            && let Some(cell) = body.observe::<Cell>()
        {
            assert!(found.replace(cell).is_none());
        }
    });
    found.expect("one unmarked sibling")
}

#[test]
fn interrupted_relayout_revisits_the_black_parent() {
    let mut heap = GcHeap::new().unwrap();
    heap.register_traceable::<Cell>();
    let scope = HandleScope::new(heap.handle_stack());
    let parent = scope
        .alloc_old(&mut heap, Cell { next: Gc::null() })
        .unwrap();
    let child = heap.alloc_old(Cell { next: Gc::null() }).unwrap();
    heap.start_incremental_mark_phase(&mut |_| {}).unwrap();
    assert_eq!(heap.incremental_mark_step(64), 1);
    assert_ne!(parent.borrow(&heap).mark_color(), MarkColor::White);
    assert!(!heap.is_marked(child.raw()));

    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parent.borrow_mut(&mut heap).edit::<true, _>(|body| {
            body.next = child;
            panic!("before record_write");
        });
    }));
    assert!(interrupted.is_err());
    assert_eq!(parent.read(&heap, |body| body.next), child);
    heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
    assert!(heap.is_marked(child.raw()));
    heap.sweep_phase();
}

#[test]
fn compound_store_shades_both_edges_before_the_next_mark_step() {
    struct Pair {
        left: Gc<Cell>,
        right: Gc<Cell>,
    }
    impl SafeTraceable for Pair {
        const TYPE_TAG: u8 = 0xB2;
        fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
            visitor.handle(&mut self.left);
            visitor.handle(&mut self.right);
        }
    }
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    heap.register_traceable::<Pair>();
    heap.register_traceable::<Cell>();
    let scope = HandleScope::new(heap.handle_stack());
    let parent = scope
        .alloc_old(
            &mut heap,
            Pair {
                left: Gc::null(),
                right: Gc::null(),
            },
        )
        .unwrap();
    heap.alloc_old(Cell { next: Gc::null() }).unwrap();
    let right = heap.alloc_old(Cell { next: Gc::null() }).unwrap();
    heap.start_incremental_mark_phase(&mut |_| {}).unwrap();
    assert_eq!(heap.incremental_mark_step(64), 1);
    assert_ne!(parent.borrow(&heap).mark_color(), MarkColor::White);
    let left = white_sibling(&heap, right);
    assert_eq!(left.borrow(&heap).unwrap().mark_color(), MarkColor::White);
    assert!(!heap.is_marked(right.raw()));
    {
        let inner = HandleScope::new(heap.handle_stack());
        let source = left.root(&heap, &inner).unwrap();
        parent
            .borrow_mut(&mut heap)
            .store_field_with(&source, right, |pair, right| {
                pair.right = right;
                &mut pair.left
            });
    }
    assert_ne!(left.borrow(&heap).unwrap().mark_color(), MarkColor::White);
    assert!(heap.is_marked(right.raw()));
    heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
    heap.sweep_phase();
}
#[test]
fn rooted_store_remembers_each_input_even_when_install_unwinds() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    for store_root in [true, false] {
        let mut heap = GcHeap::new().unwrap();
        heap.register_traceable::<Cell>();
        let empty = || Cell { next: Gc::null() };
        let roots = HandleScope::new(heap.handle_stack());
        let parent = roots.alloc_old(&mut heap, empty()).unwrap();
        {
            let scope = HandleScope::new(heap.handle_stack());
            let old = scope.alloc_old(&mut heap, empty()).unwrap();
            let young = scope.alloc(&mut heap, empty()).unwrap();
            let expected = young.for_store(&heap);
            let (root, value) = if store_root {
                (young, old.for_store(&heap))
            } else {
                (old, expected)
            };
            if store_root {
                assert!(
                    catch_unwind(AssertUnwindSafe(|| {
                        parent
                            .borrow_mut(&mut heap)
                            .store_field_with(&root, value, |body, _| {
                                assert!(body.next.is_null());
                                panic!("interrupted before root publication")
                            })
                    }))
                    .is_err()
                );
                assert!(parent.read(&heap, |body| body.next.is_null()));
                parent
                    .borrow_mut(&mut heap)
                    .store_field(&root, crate::gc_field!(Cell, next));
            } else {
                assert!(
                    catch_unwind(AssertUnwindSafe(|| {
                        parent.borrow_mut(&mut heap).store_field_with(
                            &root,
                            value,
                            |body, value| {
                                body.next = value;
                                panic!("interrupted after associated value publication")
                            },
                        )
                    }))
                    .is_err()
                );
            }
            assert_eq!(parent.read(&heap, |body| body.next), expected);
            assert!(parent.borrow(&heap).is_remembered());
        }
        heap.collect_minor(crate::EmptyRoots).unwrap();
        let child = parent.read(&heap, |body| body.next);
        assert_eq!(heap.debug_header_tag(child), Some(Cell::TYPE_TAG));
    }
}

#[test]
fn single_slot_remembers_once_and_shades_after_remembering() {
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    heap.register_traceable::<Cell>();
    let scope = HandleScope::new(heap.handle_stack());
    let empty = || Cell { next: Gc::null() };
    let parent = scope.alloc_old(&mut heap, empty()).unwrap();
    let white = scope.alloc_old(&mut heap, empty()).unwrap();
    let young = scope.alloc(&mut heap, empty()).unwrap();
    let owner = parent.load(&heap);
    heap.marking.start_cycle();
    let store = |heap: &mut GcHeap, next: Gc<Cell>| {
        heap.store_field(owner, next, |body| &mut body.next);
    };
    store(&mut heap, Gc::null());
    assert!(heap.remembered_parents.is_empty());
    assert_eq!(heap.marking.pending(), 0);
    let child = young.load(&heap);
    store(&mut heap, child);
    store(&mut heap, child);
    assert_eq!(heap.remembered_parents.as_slice(), &[parent.raw()]);
    assert_eq!(heap.marking.pending(), 0);
    let old = white.load(&heap);
    store(&mut heap, old);
    assert!(heap.is_marked(old.raw()));
    assert_eq!(heap.marking.pending(), 1);
    store(&mut heap, owner);
    assert!(heap.is_marked(parent.raw()));
    assert_eq!(heap.remembered_parents.as_slice(), &[parent.raw()]);
    heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
    heap.sweep_phase();
}
