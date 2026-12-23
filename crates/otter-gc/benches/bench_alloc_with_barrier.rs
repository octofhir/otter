//! Bench: alloc + one pointer-store via the write barrier.
//!
//! Target: ≤ 30 ns per iteration.

use criterion::{Criterion, criterion_group, criterion_main};
use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{Gc, GcHeap, init_cage_with_size};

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
            let p = heap.alloc(Pair { next: Gc::null() }).expect("alloc");
            let q = heap.alloc(Pair { next: Gc::null() }).expect("alloc");
            // Write q into p.next + barrier.
            unsafe {
                let payload = (p.as_header_ptr() as *mut u8)
                    .add(std::mem::size_of::<otter_gc::GcHeader>())
                    as *mut Pair;
                let slot = std::ptr::addr_of_mut!((*payload).next);
                (*slot) = q;
                heap.write_barrier(p, q);
            }
        });
    });
}

criterion_group!(benches, bench);
criterion_main!(benches);
