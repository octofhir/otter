//! Fixed-work direct embedding measurements, one scenario per process.
//!
//! # Contents
//! Template preparation, script and named calls, teardown and parallel throughput.
//!
//! # Invariants
//! Both paths run the same initialization and validated first request.
//! A template runs initialization once. The batch includes isolate teardown.
//! Use separate processes to compare peak RSS.
//!
//! # See also
//! The runtime principles guide describes how to run these measurements.

use otter_runtime::embedding::{Runtime, RuntimeTemplate, SourceInput};
use std::sync::Barrier;
use std::time::Instant;

fn request(
    template: Option<&RuntimeTemplate>,
    source: &str,
    expected: &str,
    direct: bool,
) -> [u64; 6] {
    let start = Instant::now();
    let mut runtime = match template {
        Some(seed) => seed.build().unwrap(),
        None => {
            let mut fresh = Runtime::builder().build().unwrap();
            fresh
                .run_script(SourceInput::from_javascript(source), "seed.js")
                .unwrap();
            fresh
        }
    };
    let ready = start.elapsed();
    let result = if direct {
        runtime.call_global("lookup", &[])
    } else {
        runtime.run_script(SourceInput::from_javascript("lookup()"), "request.js")
    }
    .unwrap();
    let responded = start.elapsed();
    assert_eq!(result.completion_string(), expected);
    let heap = runtime.heap_accounting_stats();
    let dropping = Instant::now();
    drop(runtime);
    let teardown = dropping.elapsed();
    [
        ready.as_nanos() as u64,
        responded.as_nanos() as u64,
        heap.tracked_bytes,
        heap.page_count as u64,
        (responded - ready).as_nanos() as u64,
        teardown.as_nanos() as u64,
    ]
}

// Keep the entire cohort live so the high-water mark includes every isolate.
// Stride 0 reads, 1 overwrites the array, larger strides touch selected slots.
fn resident(rows: usize, isolates: usize, stride: usize) {
    assert!((1..=8_000_000).contains(&rows) && isolates > 0);
    let setup = format!("const data = new Array({rows}).fill(17);");
    let template = Runtime::builder()
        .build_template(SourceInput::from_javascript(&setup), "table.js")
        .unwrap();
    let edit = match stride {
        0 => String::new(),
        1 => "data.fill(42);".to_owned(),
        _ => format!("for (let i=0; i<data.length; i+={stride}) data[i]=42;"),
    };
    let script = format!("if (data[0] !== 17) throw Error('alias'); {edit} data[0]");
    let mut live = Vec::with_capacity(isolates);
    let start = Instant::now();
    for _ in 0..isolates {
        let mut runtime = template.build().unwrap();
        let value = runtime.eval(SourceInput::from_javascript(&script)).unwrap();
        assert_eq!(
            value.completion_string(),
            if stride == 0 { "17" } else { "42" }
        );
        live.push(runtime);
    }
    let elapsed = start.elapsed();
    println!(
        "{}",
        serde_json::json!({
            "mode":"resident", "rows":rows, "isolates":live.len(), "stride":stride,
            "image_bytes":template.heap_image_bytes(), "batch_ns":elapsed.as_nanos(),
        })
    );
}

// Initialize a catalog or warm all but one library function. Keep each
// restored isolate alive to measure retained memory across the cohort.
fn cohort(mode: &str, rows: usize, isolates: usize) {
    assert!((1..=100_000).contains(&rows) && isolates > 0);
    let (setup, script, expected) = if mode == "library" {
        use std::fmt::Write;
        let mut setup = String::from("const lib = [");
        for i in 0..rows {
            write!(setup, "function(x) {{return x.value + {i}}},").unwrap();
        }
        setup.push_str(
            "]; for (const f of lib) f({value:1}); const request = x => x.value + lib.length;",
        );
        (
            setup,
            "request({value:42})".to_owned(),
            (rows + 42).to_string(),
        )
    } else if mode == "patterns" {
        let setup = format!(
            r#"const patterns = [];
               for (let i = 0; i < {rows}; ++i)
                   patterns.push(new RegExp("^route-" + i + "-([a-z]+)$", "gi"));"#
        );
        (
            setup,
            format!("patterns[{}].exec('route-{}-ABC')[1]", rows - 1, rows - 1),
            "ABC".to_owned(),
        )
    } else if mode == "constants" {
        use std::fmt::Write;
        let mut setup = String::from("function catalog() { return {");
        for i in 0..rows {
            write!(setup, r#""catalog/注文/{i:06}/description":{i},"#).unwrap();
        }
        setup.push_str("}; } const table = catalog();");
        (
            setup,
            format!("table['catalog/注文/{:06}/description']", rows - 1),
            (rows - 1).to_string(),
        )
    } else {
        let setup = format!(
            r#"
        const table = {{}};
        for (let i = 0; i < {rows}; ++i) table["key" + i] = i;
    "#
        );
        (
            setup,
            format!("table.key0 + table.key{}", rows - 1),
            (rows - 1).to_string(),
        )
    };
    let account = otter_runtime::embedding::ResourceAccount::default();
    let template = Runtime::builder()
        .resource_account(account.clone())
        .build_template(SourceInput::from_javascript(&setup), "catalog.js")
        .unwrap();
    let mut live = Vec::with_capacity(isolates);
    let start = Instant::now();
    for _ in 0..isolates {
        let mut runtime = template.build().unwrap();
        let value = runtime.eval(SourceInput::from_javascript(&script)).unwrap();
        assert_eq!(value.completion_string(), expected);
        live.push(runtime);
    }
    let elapsed = start.elapsed();
    println!(
        "{}",
        serde_json::json!({
            "mode":mode, "source_bytes":account.snapshot().get(otter_runtime::embedding::ResourceClass::SourceModuleBytes).current(), "rows":rows, "isolates":live.len(),
            "image_bytes":template.heap_image_bytes(), "batch_ns":elapsed.as_nanos(),
        })
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args
        .next()
        .expect("embedding fresh|template|direct ROWS THREADS RUNS_PER_THREAD or resident|properties|constants|patterns|library ROWS ISOLATES [STRIDE]");
    let mut number = || args.next().unwrap().parse::<usize>().unwrap();
    let (rows, threads) = (number(), number());
    if matches!(
        mode.as_str(),
        "properties" | "constants" | "patterns" | "library"
    ) {
        return cohort(&mode, rows, threads);
    }
    let runs = number();
    if mode == "resident" {
        return resident(rows, threads, runs);
    }
    assert!(threads > 0 && runs > 0 && rows <= 100_000);
    let source = format!(
        r#"
        const rows = [];
        for (let i = 0; i < {rows}; ++i) rows.push({{id:i, price:i*3}});
        let calls = 0;
        function lookup() {{
            let total = 0;
            for (let i = 0; i < rows.length; i += 31) total += rows[i].price;
            return ++calls + ":" + total;
        }}
    "#
    );
    let expected = format!(
        "1:{}",
        (0..rows).step_by(31).map(|i| i as u64 * 3).sum::<u64>()
    );
    let start = Instant::now();
    let template = match mode.as_str() {
        "fresh" => None,
        "template" | "direct" => Some(
            Runtime::builder()
                .build_template(SourceInput::from_javascript(&source), "seed.js")
                .unwrap(),
        ),
        _ => panic!("unknown mode"),
    };
    let setup = start.elapsed();
    let run = || request(template.as_ref(), &source, &expected, mode == "direct");
    for _ in 0..3 {
        run();
    }
    let barrier = Barrier::new(threads + 1);
    let (batch, samples) = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut samples = Vec::with_capacity(runs);
                    barrier.wait();
                    for _ in 0..runs {
                        samples.push(run());
                    }
                    samples
                })
            })
            .collect();
        let start = Instant::now();
        barrier.wait();
        let samples: Vec<_> = workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect();
        (start.elapsed(), samples)
    });
    let percentile = |index: usize, p: usize| {
        let mut values: Vec<_> = samples.iter().map(|s| s[index]).collect();
        values.sort_unstable();
        values[(values.len() * p).div_ceil(100) - 1]
    };
    println!(
        "{}",
        serde_json::json!({
            "mode": mode, "rows": rows, "threads": threads, "requests": samples.len(),
            "prepare_ns": if template.is_some() { setup.as_nanos() } else { 0 },
            "image_bytes": template.as_ref().map_or(0, RuntimeTemplate::heap_image_bytes),
            "ready_p50_ns": percentile(0,50), "response_p50_ns": percentile(1,50),
            "response_p95_ns": percentile(1,95), "tracked_p50_bytes": percentile(2,50),
            "turn_p50_ns": percentile(4,50), "teardown_p50_ns": percentile(5,50),
            "pages_p50": percentile(3,50), "requests_per_sec": samples.len() as f64 / batch.as_secs_f64()
        })
    );
}
