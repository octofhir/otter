# Exclusive pages and scoped GC workers

Local macOS arm64 timings, no stress or verifier. Each comparison alternates
release binaries in ABBA BAAB blocks. Percentiles use nearest rank over
individual pauses. These are isolated GC workloads, not JavaScript throughput.

## Evacuation

Compare `95ee56693` with `a6223244c` using
[site_pauses](../../crates/otter-gc/examples/site_pauses.rs). Keep half the
objects alive. Use the default 8,192 objects for 20 blocks and change the
batch size to 49,152 for five blocks to cross the parallel threshold.
Each process contributes 50 pauses per site count after five warmups.

Minor GC in microseconds, before → after:

| Objects | Sites | p50 | p95 | p99 |
| ---: | ---: | ---: | ---: | ---: |
| 8,192 | 1 | 40.08 → 39.54 | 48.13 → 48.54 | 53.79 → 54.71 |
| 8,192 | 1,024 | 43.67 → 43.46 | 52.00 → 51.96 | 56.25 → 57.13 |
| 49,152 | 1 | 256.00 → 255.13 | 350.21 → 341.00 | 532.13 → 462.38 |
| 49,152 | 1,024 | 275.46 → 274.67 | 389.67 → 348.71 | 655.92 → 483.67 |

Medians barely changed. The smaller batch had slightly higher p99, the
larger batch lower p99. Helper scheduling varies; this run does not
establish a durable tail-latency improvement.

## Fully rooted old generation

Compare `a6223244c` with scoped workers. Copy
[parallel_mark](../../crates/otter-gc/examples/parallel_mark.rs) to the
baseline and run the same workload in each checkout:

```bash
cargo run --release --locked -p otter-gc --example parallel_mark
```

The measured binaries used the CLI release GC library, opt-level 3, thin
LTO, one codegen unit and debuginfo 1. Five blocks give 600 timed full
collections per variant. Each process keeps 96,000 old leaves alive for
five warmups and 30 samples, then checks every payload outside the timer.

Full GC in milliseconds, before → after:

| p50 | p95 | p99 |
| ---: | ---: | ---: |
| 0.576 → 0.550 | 0.761 → 0.691 | 0.931 → 0.814 |

The collector drains its original list instead of copying all pending headers
to a temporary queue. Helpers still allocate local vectors and receive chunks.
This workload starts with many independent roots; it does not measure deep
graphs, concurrent marking or finalization costs separately.

## Interpreter check

Median wall time in milliseconds over 18 process launches per variant,
including startup, with `--interpreter`. The first workload rotates 120,000
self-referencing records through a 1,024-slot array and sums their IDs.
The second sums the property of 300,000 temporary records using int32
addition. Every run checked the checksum (7199940000 and 2050177040).

| Change | Cycles | Temporaries |
| --- | ---: | ---: |
| Exclusive pages | 37.14 → 36.84 | 38.54 → 38.44 |
| Scoped workers | 36.06 → 36.06 | 37.53 → 37.45 |

The difference between sessions exceeds the change within each pair.
Neither comparison shows a clear interpreter speedup.
