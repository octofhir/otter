# Typed isolate roots and owned frame inputs

macOS arm64, release. A uses the runtime from `c44bd036c` before the
compile-time variance change in `471116eb0`. B includes the typed isolate
root set, scoped publication and owned input queues. Each activation stack
now allocates one reference-counted queue. Nested publications share its
storage. Registration checks for duplicates once when entering a scope.
Collector walks are linear in the number of distinct sources.

## Interpreter

Follow [typed edges](2026-12-23-typed-edges.md). Run each [script](../scripts)
with one appended `engineKernel();` through `otter --interpreter --timeout 0 -p`.
Check the printed value every time, discard one warm-up per binary and run
six ABBA BAAB blocks. Times include launch and parsing. Quantiles use
nearest rank, so p99 here is the slowest observation.

| Script | Runs each | Median ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: |
| property-polymorphic | 24 | 165.48 → 169.45 | 180.19 → 170.96 | 198.52 → 171.31 |
| string-concat | 24 | 67.53 → 67.71 | 72.48 → 79.83 | 76.65 → 82.65 |
| shape-branches | 24 | 17.81 → 17.91 | 19.18 → 19.01 | 19.22 → 19.22 |
| bigint-results | 24 | 20.55 → 20.75 | 21.63 → 22.07 | 22.35 → 22.14 |

In a separate experiment use `/usr/bin/time -l`, the same interpreter
flags, one warm-up per binary and three BAAB ABBA blocks. Repeat the
kernel call within the process as indicated. The startup control evaluates
`42`. The final two workloads exercise frame staging directly. All numbers
are medians of 12 processes per variant.

| Script | Calls | Instructions A → B (millions) | Change | Elapsed ms |
| --- | ---: | ---: | ---: | ---: |
| startup | 0 | 69.865 → 69.793 | -0.10% | 14.08 → 13.69 |
| shape-branches | 8 | 372.587 → 372.268 | -0.09% | 37.80 → 37.59 |
| bigint-results | 8 | 1266.874 → 1271.941 | +0.40% | 75.22 → 75.52 |
| property-polymorphic | 2 | 5476.889 → 5470.060 | -0.12% | 321.85 → 329.16 |
| string-concat | 3 | 2655.159 → 2670.455 | +0.58% | 175.21 → 177.17 |
| method-call-monomorphic | 1 | 3171.148 → 3201.519 | +0.96% | 190.05 → 191.34 |
| spread-call-family | 1 | 3667.634 → 3706.095 | +1.05% | 239.68 → 242.83 |

## Collector

The release examples use eight ABBA BAAB blocks of `parallel_mark`
and twenty of `site_pauses`. These measure GC pauses with no active
interpreter. They cannot isolate the cost of tracing an activation.

| Collection | Pauses each | Median µs | p95 µs | p99 µs |
| --- | ---: | ---: | ---: | ---: |
| full | 960 | 1372.85 → 1372.50 | 1651.62 → 1711.54 | 2329.17 → 2364.88 |
| minor, sites = 1 | 4000 | 58.00 → 57.33 | 69.25 → 75.75 | 149.54 → 147.08 |
| minor, sites = 1024 | 4000 | 58.17 → 58.04 | 62.38 → 64.88 | 125.79 → 172.92 |

## Interpretation

The property median rose 2.4% and string p95 rose 10.1%. Property
instructions fell slightly even though the repeated-call wall time also
rose. The full pause median was stable, but p95 and p99 rose. At 1,024
sites the minor p99 grew 37.5%. This pair leaves the earlier tail concern
open. The one-site minor tail moved in the other direction.

To narrow down the call overhead, compare an intermediate build with
only the typed isolate root changes against B. Use two BAAB ABBA blocks
and the same instruction procedure. Method calls went from 3,170.856 to
3,201.211 million instructions and spread calls from 3,670.274 to 3,705.959
million. The additional work appears after the isolate root change, in the
combined changes to scoped registration and queue ownership. The method
kernel has one million calls, so the difference is about 30 instructions
per call across the whole workload. This experiment cannot distinguish
individual borrow checks from changes to generated Rust code layout.

## Correctness

Seven programs ran in all three modes at stress strides 1 through 16
with verification enabled. All 336 outputs matched the unstressed
interpreter. The new [resume test](../../crates/otter-difftest/corpus/queued_resume_roots.js)
covers fulfilled and rejected promises after a derived constructor call
with spilled arguments. The unstressed differential run agreed on 391
programs. These checks leave the full stress corpus unmeasured.
