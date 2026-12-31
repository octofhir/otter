//! Cycle reclamation — `a → b → a` collected by full GC even
//! though no reference count would ever hit zero.
//!
//! Synthetic `Cons { car: u32, cdr: Gc<Cons> }`.

#![forbid(unsafe_code)]

use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, HandleScope};

#[derive(Debug)]
struct Cons {
    car: u32,
    cdr: Gc<Cons>,
}

impl SafeTraceable for Cons {
    const TYPE_TAG: u8 = 0x30;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.cdr);
    }
}

#[test]
fn full_gc_reclaims_unreachable_cycle() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Cons>();

    // Build an unreachable cycle.
    {
        let scope = HandleScope::new(heap.handle_stack());
        let cons = |car| Cons {
            car,
            cdr: Gc::null(),
        };
        let a = scope.alloc(&mut heap, cons(1)).unwrap();
        let b = scope.alloc(&mut heap, cons(2)).unwrap();
        a.store_field(&mut heap, &b, otter_gc::gc_field!(Cons, cdr));
        b.store_field(&mut heap, &a, otter_gc::gc_field!(Cons, cdr));
        heap.collect_full(&mut |_| {}).expect("full GC");
        assert_eq!(a.read(&heap, |node| node.car), 1);
        assert_eq!(b.read(&heap, |node| node.car), 2);
    }
    heap.collect_full(&mut |_| {}).expect("full GC");
    let mut live = 0usize;
    heap.for_each_live_body(|_, _| live += 1);
    assert_eq!(live, 0, "unrooted cycle was retained");
}
