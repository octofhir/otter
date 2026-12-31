# Allocation-site feedback and GC pauses

On macOS arm64, compare `3690b9832` with the safe allocation-site directory
using the same [site_pauses example](../../crates/otter-gc/examples/site_pauses.rs).
Build both with rustc 1.100.0-beta.7, opt-level 3, thin LTO, one codegen unit
and debuginfo 1. The measurements used the GC libraries from the CLI release
builds. To repeat the workload with Cargo, copy the example to the baseline
and run this command in each checkout:

```bash
cargo run --release --locked -p otter-gc --example site_pauses
```

Alternate processes in ABBA BAAB order for 20 blocks, A being the baseline.
No stress setting or background builds. Each process runs both site counts
on separate heaps, discards five warmups and reports 50 rounds per heap.
This gives 4,000 samples per variant per configuration. Registration happens
only once per heap, so that column has 80 independent samples.

Times in microseconds, before → after. Each allocation batch creates 8,192
tagged 32-byte payloads, roots every second cell through a minor GC and drops
all those roots before explicit full GC. The separate feedback loop records
8,192 births without allocating. The benchmark forces young placement even
when a site reaches a final decision.

| Sites | Registration p50 | Feedback p50 | Allocation p50 |
| ---: | ---: | ---: | ---: |
| 1 | 1.333 → 0.583 | 7.125 → 7.708 | 48.667 → 47.625 |
| 1,024 | 5.583 → 5.125 | 7.333 → 8.250 | 47.542 → 47.625 |

| Sites | Collection | p50 | p95 | p99 |
| ---: | --- | ---: | ---: | ---: |
| 1 | Minor | 38.833 → 38.916 | 46.459 → 46.708 | 49.916 → 50.833 |
| 1 | Full | 7.291 → 7.208 | 9.500 → 9.458 | 14.333 → 14.250 |
| 1,024 | Minor | 42.458 → 42.417 | 50.334 → 50.167 | 54.500 → 54.167 |
| 1,024 | Full | 8.000 → 7.500 | 10.458 → 9.667 | 17.959 → 13.875 |

The isolated feedback loop regressed by 8–13%. Minor medians barely changed.
Tail latencies varied substantially between runs; the lower full-GC p99 for
1,024 sites is not evidence of a general speedup. This workload excludes
JavaScript execution, large heaps and long-lived graphs.
