//! Measure object creation and explicit full collections in a direct embedder.
//!
//! # Contents
//! One warmed JS function creates a batch. Rust times the call, collection
//! with the batch rooted, and collection after clearing the only owner.
//!
//! # Invariants
//! Each measured call returns a checked result. GC counters include any
//! automatic collections during creation. Timings exclude printing and setup.
//!
//! # See also
//! - `docs/reviews/embedding-roadmap.md`

#![forbid(unsafe_code)]

use otter_runtime::embedding::{CallArgument, OtterError, Runtime, SourceInput};
use std::time::Instant;

const SOURCE: &str = r#"
let batch;
function create(n) {
    batch = new Array(n);
    for (let i = 0; i < n; i++) batch[i] = {id: i, active: true, next: i+1};
    return batch.length;
}
function checkAndRelease() {
    for (let i = 0; i < batch.length; i++) {
        const o = batch[i];
        if (o.id !== i || o.active !== true || o.next !== i+1) throw Error("invalid object");
    }
    batch = null;
    return true;
}
"#;

fn collect(runtime: &mut Runtime) -> Result<u128, OtterError> {
    let cycles = runtime.heap_stats().gc_cycles;
    let start = Instant::now();
    runtime.force_gc()?;
    let ns = start.elapsed().as_nanos();
    assert_eq!(runtime.heap_stats().gc_cycles, cycles + 1);
    Ok(ns)
}

fn main() -> Result<(), OtterError> {
    let mut runtime = Runtime::builder().build()?;
    runtime.run_script(SourceInput::from_javascript(SOURCE), "object_gc.js")?;
    let create = runtime.global_function("create")?;
    let release = runtime.global_function("checkAndRelease")?;
    println!(
        "objects,round,create_ns,rooted_gc_ns,released_gc_ns,allocated_bytes,minor,major,rooted_bytes,released_bytes"
    );
    for n in [0, 1024, 16384, 65536] {
        let expected = n.to_string();
        for round in 0..13 {
            let before = runtime.heap_stats();
            let (bytes, minor, major) = (
                before.alloc_bytes_total,
                before.minor_gc_cycles,
                before.gc_cycles,
            );
            let start = Instant::now();
            let result = runtime.call(create, &[CallArgument::Number(f64::from(n))])?;
            let create_ns = start.elapsed().as_nanos();
            assert_eq!(result.completion_string(), expected);
            let after = runtime.heap_stats();
            let allocated = after.alloc_bytes_total - bytes;
            let minor = after.minor_gc_cycles - minor;
            let major = after.gc_cycles - major;
            let rooted_ns = collect(&mut runtime)?;
            let rooted = runtime.heap_stats().live_bytes;
            assert_eq!(runtime.call(release, &[])?.completion_string(), "true");
            let released_ns = collect(&mut runtime)?;
            let released = runtime.heap_stats().live_bytes;
            if round >= 2 {
                println!(
                    "{n},{round},{create_ns},{rooted_ns},{released_ns},{allocated},{minor},{major},{rooted},{released}"
                );
            }
        }
    }
    runtime.release_function(create);
    runtime.release_function(release);
    Ok(())
}
