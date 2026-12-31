//! Bench: full 4 MiB young-gen scavenge with ~50 % survival.
//!
//! Target: ≤ 5 ms wall.

#![forbid(unsafe_code)]

use criterion::{Criterion, criterion_group, criterion_main};
use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{GcHeap, HandleScope, init_cage_with_size};

struct Cell {
    _payload: [u8; 64],
}

impl SafeTraceable for Cell {
    const TYPE_TAG: u8 = 0xF2;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

fn bench(c: &mut Criterion) {
    let _ = init_cage_with_size(512 * 1024 * 1024);
    c.bench_function("scavenge_4mb_50pct", |b| {
        b.iter_custom(|iters| {
            let start = std::time::Instant::now();
            for _ in 0..iters {
                let mut heap = GcHeap::new().expect("heap");
                heap.register_traceable::<Cell>();
                let scope = HandleScope::new(heap.handle_stack());
                // Allocate ~4 MiB of 72-byte (cell-aligned) Cells
                // = ~58_000 cells. Root every other one for ~50%
                // survival.
                for i in 0..58_000u32 {
                    let cell = Cell { _payload: [0; 64] };
                    let failed = if i & 1 == 0 {
                        scope.alloc(&mut heap, cell).is_err()
                    } else {
                        heap.alloc(cell).is_err()
                    };
                    if failed {
                        break;
                    }
                }
                heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
            }
            start.elapsed()
        });
    });
}

criterion_group!(benches, bench);
criterion_main!(benches);
