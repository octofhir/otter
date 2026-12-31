//! Bench: alloc + one pointer-store via the write barrier.
//!
//! Target: ≤ 30 ns per iteration.

#![forbid(unsafe_code)]

use criterion::{Criterion, criterion_group, criterion_main};
use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, HandleScope, init_cage_with_size};

struct Pair {
    next: Gc<Pair>,
}

impl SafeTraceable for Pair {
    const TYPE_TAG: u8 = 0xF1;
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.next);
    }
}

fn bench(c: &mut Criterion) {
    let _ = init_cage_with_size(512 * 1024 * 1024);
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Pair>();
    c.bench_function("alloc_with_barrier", |b| {
        b.iter(|| {
            let scope = HandleScope::new(heap.handle_stack());
            let p = scope
                .alloc(&mut heap, Pair { next: Gc::null() })
                .expect("alloc");
            let q = scope
                .alloc(&mut heap, Pair { next: Gc::null() })
                .expect("alloc");
            p.store_field(&mut heap, &q, otter_gc::gc_field!(Pair, next));
        });
    });
}

criterion_group!(benches, bench);
criterion_main!(benches);
