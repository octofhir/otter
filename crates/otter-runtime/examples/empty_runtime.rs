//! Minimal direct host for the embedding footprint benchmark.

fn main() {
    let runtime = otter_runtime::Runtime::builder().build().expect("runtime");
    std::hint::black_box(&runtime);
}
