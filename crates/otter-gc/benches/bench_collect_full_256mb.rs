//! Bench: STW full GC at 256 MiB live.
//!
//! Target: ≤ 50 ms wall.

#![forbid(unsafe_code)]

use criterion::{Criterion, criterion_group, criterion_main};
use otter_gc::trace::{BodyTracer, SafeTraceable};
use otter_gc::{GcHeap, HandleScope, init_cage_with_size};

struct Block {
    _payload: [u8; 1024], // 1 KiB
}

impl SafeTraceable for Block {
    const TYPE_TAG: u8 = 0xF3;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

fn bench(c: &mut Criterion) {
    // Cage size: 512 MiB so 256 MiB live + scratch fits.
    let _ = init_cage_with_size(512 * 1024 * 1024);
    let mut group = c.benchmark_group("collect_full_256mb");
    // Reduce sample count — single-iter wall time is multi-ms.
    group.sample_size(10);
    group.bench_function("256MiB_live", |b| {
        b.iter_custom(|iters| {
            let mut total = std::time::Duration::ZERO;
            for _ in 0..iters {
                let mut heap = GcHeap::new().expect("heap");
                heap.register_traceable::<Block>();
                let scope = HandleScope::new(heap.handle_stack());
                // 256 MiB / ~1.04 KiB ≈ 256_000 blocks.
                for _ in 0..256_000u32 {
                    if scope
                        .alloc(
                            &mut heap,
                            Block {
                                _payload: [0; 1024],
                            },
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                // Promote everything to old-gen so the full GC
                // does meaningful work.
                heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
                heap.collect_minor(otter_gc::EmptyRoots).expect("minor GC");
                let start = std::time::Instant::now();
                heap.collect_full(&mut |_| {}).expect("full GC");
                total += start.elapsed();
            }
            total
        });
    });
    group.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
