//! Direct host with Web APIs installed for the embedding footprint benchmark.

use otter_web::WebApiBuilderExt;

fn main() {
    let runtime = otter_runtime::Runtime::builder()
        .with_web_apis()
        .build()
        .expect("web runtime");
    std::hint::black_box(&runtime);
}
