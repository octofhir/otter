# Session roots and heap-checked casts

macOS arm64, release, A at `6586aa34e`. B includes per-session strong and
weak arenas, region ownership checks and VM-only cell decoding. Both use
the original 4-byte handles and 8-byte values. The session API is opt-in.
These workloads measure changes to shared paths, including the removal of
the global root walk. They do not isolate the cost of creating a session.

## Interpreter

As in [typed edges](2026-12-23-typed-edges.md), append `engineKernel();`
to each workload in [scripts](../scripts) and pass the source to
`otter --interpreter --timeout 0 -p`. Check every completion against A.
One warm-up each, then six ABBA BAAB blocks. Timings include process startup
and parsing. Both tails use nearest rank, so p99 here is the maximum.

| Script | Processes each | Median ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: |
| property-polymorphic | 24 | 166.67 → 166.82 | 177.13 → 168.55 | 197.61 → 169.16 |
| string-concat | 24 | 66.84 → 67.85 | 82.22 → 75.71 | 82.32 → 75.73 |
| shape-branches | 24 | 16.93 → 18.17 | 17.66 → 19.61 | 18.33 → 20.00 |
| bigint-results | 24 | 19.87 → 21.02 | 20.53 → 22.10 | 20.61 → 22.15 |

For retired instructions, repeat the call within each process. Run
`/usr/bin/time -l` with the same flags and check the final result. Startup
evaluates `42`. After warm-up, take the median of 12 processes per build
in BAAB ABBA order.

| Script | Calls | A million | B million | Change |
| --- | ---: | ---: | ---: | ---: |
| startup | 0 | 69.646 | 70.074 | +0.61% |
| shape-branches | 8 | 371.721 | 373.216 | +0.40% |
| bigint-results | 8 | 1269.998 | 1266.686 | -0.26% |
| property-polymorphic | 2 | 5476.871 | 5478.369 | +0.03% |
| string-concat | 3 | 2648.495 | 2653.917 | +0.20% |

## Collector

Release examples with stress disabled, alternating in the same eight-run
order as the interpreter. Pool individual pauses from `parallel_mark`
(eight blocks) and `site_pauses` (20 blocks per build pair).

| Collection | Pauses each | Median µs | p95 µs | p99 µs |
| --- | ---: | ---: | ---: | ---: |
| full | 960 | 1396.15 → 1380.79 | 1753.08 → 1759.12 | 2537.33 → 2472.00 |
| minor, sites = 1 | 4000 | 57.83 → 57.75 | 83.50 → 70.71 | 168.71 → 146.04 |
| minor, sites = 1024 | 4000 | 58.33 → 58.29 | 72.29 → 69.50 | 170.54 → 170.67 |

## Startup control and interpretation

The first pair showed median slowdowns of 7.3% on shape branches and
5.8% on BigInt. The instruction experiment also saw a startup median of
12.78 → 14.56 ms for `42`. To check sensitivity to launch conditions,
copy both binaries to fresh paths using the same Python `shutil.copy`
operation. Measure one call with six BAAB ABBA blocks after warm-up,
including a separate `42` control.

| Script | Processes each | Median ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: |
| startup | 24 | 12.47 → 12.36 | 12.97 → 13.24 | 13.10 → 13.26 |
| shape-branches | 24 | 18.30 → 18.18 | 19.02 → 18.80 | 19.07 → 19.51 |
| bigint-results | 24 | 21.13 → 21.11 | 22.32 → 21.83 | 22.39 → 22.07 |
| string-concat | 24 | 67.94 → 68.32 | 71.48 → 79.05 | 83.31 → 80.67 |
| property-polymorphic | 24 | 168.41 → 166.89 | 211.25 → 206.08 | 216.06 → 235.10 |

The two largest median slowdowns did not reproduce in this control.
The changed order and time of measurement prevent attributing that
difference to copying alone. String concatenation was slower at the
median in both runs. Its control p95 rose from 71.48 to 79.05 ms.
Retired instructions rose slightly on three kernels. BigInt used fewer.
The full-pause p99 fell in this pair, while p95 increased. This does
not establish a fix for the earlier full-pause tail regression.

The runtime pair ends at `c44bd036c`. The subsequent change to invariant
phantom markers was checked separately with compile-fail tests. Six
moving-root scenarios at strides 1 through 16 passed in all three modes
(288 observations). The unstressed differential run agreed on 390 programs.
