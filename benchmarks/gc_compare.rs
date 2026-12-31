//! Compare embedded evaluation and explicit collection in separate release builds.
//!
//! # Contents
//! One cycle-heavy workload with two retention policies and per-phase timings.
//!
//! # Invariants
//! Both engines run identical scripts with automatic collection enabled.
//! Validation and cleanup are outside the measured phases.
//!
//! # See also
//! docs/reviews/embedding-roadmap.md for build instructions and caveats.

use std::time::Instant;

fn main() {
    #[cfg(feature = "oxide")]
    let rt = quickjs_oxide::engine::api::core::Runtime::new();
    #[cfg(feature = "oxide")]
    let ctx = rt.context();
    #[cfg(not(feature = "oxide"))]
    let mut rt = otter_runtime::Runtime::new();

    macro_rules! eval {
        ($src:expr) => {{
            #[cfg(feature = "oxide")]
            let result = rt.print_value(&ctx.eval($src).unwrap()).unwrap();
            #[cfg(not(feature = "oxide"))]
            let result = rt
                .eval(otter_runtime::SourceInput::from_javascript($src.to_owned()))
                .unwrap()
                .completion_string()
                .to_owned();
            result
        }};
    }
    macro_rules! collect {
        () => {{
            #[cfg(feature = "oxide")]
            rt.run_gc().unwrap();
            #[cfg(not(feature = "oxide"))]
            rt.force_gc().unwrap();
        }};
    }

    eval!(
        r#"
        globalThis.kept = null;
        function batch(keep) {
            const rows = [];
            for (let i = 0; i < 30000; i++) {
                const o = {x:i, y:i+1};
                o.self = o;
                rows.push(o);
            }
            globalThis.kept = keep ? rows : null;
            return rows[29999].y;
        }
        0
    "#
    );
    for keep in [false, true] {
        let script = if keep { "batch(true)" } else { "batch(false)" };
        let mut times = [Vec::new(), Vec::new(), Vec::new()];
        for i in 0..24 {
            let start = Instant::now();
            let result = eval!(script);
            let elapsed = start.elapsed();
            let start = Instant::now();
            collect!();
            let pause = start.elapsed();
            let start = Instant::now();
            collect!();
            let repeat = start.elapsed();
            assert_eq!(result, "30000");
            if keep {
                assert_eq!(eval!("kept[29999].self.y"), "30000");
            } else {
                assert_eq!(eval!("kept === null ? 1 : 0"), "1");
            }
            eval!("kept=null;0");
            collect!();
            if i >= 3 {
                times[0].push(elapsed);
                times[1].push(pause);
                times[2].push(repeat);
            }
        }
        for (phase, mut samples) in ["eval", "gc", "repeat_gc"].into_iter().zip(times) {
            samples.sort_unstable();
            println!(
                "keep={keep} {phase} p50={:?} p95={:?}",
                samples[10], samples[19]
            );
        }
    }
}
