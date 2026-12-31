# Typed fields, shape tables and allocation checks

macOS arm64, release, without stress or verification. Each pair uses ABBA
BAAB blocks with A as the earlier binary. These workloads measure different
parts of the change, not total engine throughput.

## Marking and relocation

For the tagged-word change, the full-collection workload in
[parallel_mark](../../crates/otter-gc/examples/parallel_mark.rs) gave
568 → 581 µs p50 and 1,004 → 1,663 µs p99. A second run with 960 samples
per binary gave 622 → 647 µs p50 and 1,101 → 1,773 µs p99. These old-space
leaves have no outgoing edges: the tail regression is observable but cannot
be attributed to classifying a tagged field from this test.

In [site_pauses](../../crates/otter-gc/examples/site_pauses.rs), 4,000 minor
pauses per binary and site count gave the following microseconds:

| Sites | p50 | p95 | p99 |
| ---: | ---: | ---: | ---: |
| 1 | 40.08 → 40.46 | 48.33 → 48.54 | 57.17 → 54.38 |
| 1,024 | 44.21 → 45.13 | 52.79 → 57.75 | 64.42 → 68.21 |

Comparing the same pre-tagged-word binary to the checked allocator
(`f608fa33f`) in a later run, 960 full pauses gave 552 → 561 µs p50,
689 → 711 µs p95 and 883 → 1,131 µs p99. For 4,000 minor pauses per case,
p50 was 38.04 → 38.29 µs at one site and 42.00 → 42.50 µs at 1,024 sites.
The full-pause tail remained higher. Compare within each pair, not across
runs: the baseline tail itself varied substantially.

## Interpreter

Run each file in [benchmarks/scripts](../scripts) followed by
`engineKernel();` using `otter --interpreter --timeout 0 -p`. The process
timer includes startup and parsing. Check the printed value on every run.
Discard the first invocation per binary, then measure 24 per binary.
The tables show median and nearest-rank p95 in milliseconds. With 24 samples
p95 is the second slowest observation.

From `d0b88dcf5` to `c46a4f4ed` (typed storage, shape roots and reads):

| Script | Median | p95 |
| --- | ---: | ---: |
| property-polymorphic.js | 128.24 → 130.04 | 130.74 → 134.17 |
| string-concat.js | 55.21 → 54.94 | 62.68 → 76.25 |
| shape-branches.js | 15.93 → 16.30 | 18.46 → 18.51 |

Neither the property workload nor the branching workload shows a speedup.

## BigInt inputs and checked allocation

The first pair measured 16.72 → 17.49 ms for 100,000 iterations of
[bigint-results.js](../scripts/bigint-results.js). That version opened a
scope before every result allocation. The final implementation first tries
the noncollecting allocator and opens a scope only on refusal.

A separate comparison used all six orders of three binaries, repeated five
times after one warm-up per binary. A is `c46a4f4ed`, B includes checked
allocation and the unconditional scope, C includes checked allocation and
the noncollecting path. The table gives median / p95 milliseconds over
30 processes per binary, with identical completion values.

| Script | A | B | C |
| --- | ---: | ---: | ---: |
| bigint-results.js | 16.31 / 16.87 | 16.96 / 17.79 | 16.69 / 17.24 |
| shape-branches.js | 14.22 / 15.21 | 14.49 / 15.43 | 14.43 / 14.99 |
| string-concat.js | 53.85 / 60.57 | 54.85 / 61.07 | 54.57 / 57.51 |

The noncollecting path recovered some of the BigInt cost. Its median was
still 2.3% higher than A. The other workloads also had slightly higher
medians; this comparison does not isolate a cost per handle or size check.
