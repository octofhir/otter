//! Miri smoke: a tiny allocate-trace-collect program that runs
//! cleanly under `cargo +nightly miri test`. Intentionally
//! small to keep miri runtime bounded; the full set of
//! integration tests exercises the rest under miri too.

#![forbid(unsafe_code)]

use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, HandleScope};

struct Cell {
    next: Gc<Cell>,
}
impl SafeTraceable for Cell {
    const TYPE_TAG: u8 = 0xB0;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.next);
    }
}

#[test]
fn miri_smoke_alloc_collect() {
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Cell>();

    let scope = HandleScope::new(heap.handle_stack());
    let b = scope.alloc(&mut heap, Cell { next: Gc::null() }).unwrap();
    {
        let inner = HandleScope::new(heap.handle_stack());
        let a = inner.alloc(&mut heap, Cell { next: Gc::null() }).unwrap();
        b.store_field(&mut heap, &a, otter_gc::gc_field!(Cell, next));
    }
    heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
    heap.collect_full(&mut |_| {}).expect("full GC");
    assert!(b.read(&heap, |cell| !cell.next.is_null()));
}
