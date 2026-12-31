//! Bench: handle-scope creation and `Local` rooting overhead.
//!
//! Targets the RAII rooting path used by VM/native code around allocation and
//! calls.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use otter_gc::test_support::OpaqueLeaf;
use otter_gc::{GcHeap, HandleScope, init_cage_with_size};

fn bench(c: &mut Criterion) {
    let _ = init_cage_with_size(512 * 1024 * 1024);
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<OpaqueLeaf>();
    let parent = HandleScope::new(heap.handle_stack());
    let cell = parent
        .alloc(&mut heap, OpaqueLeaf { payload: 1 })
        .expect("alloc");

    let mut group = c.benchmark_group("handle_scope_overhead");
    group.throughput(Throughput::Elements(16));
    group.bench_function("scope_with_16_locals", |b| {
        b.iter(|| {
            let scope = HandleScope::new(heap.handle_stack());
            for _ in 0..16 {
                let local = scope.duplicate(&cell);
                std::hint::black_box(local);
            }
        });
    });
    group.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
