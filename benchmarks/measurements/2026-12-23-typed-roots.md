# Typed roots and nursery forwarding

macOS arm64, release builds. The interpreter baseline is `e32883d0e`.
The GC-only baseline examples were built with the early root-set selector
and fixed snapshot count from `2556b263d`, before changing pending roots
or the evacuation path. Compare within each pair. The old-space pause
distribution in particular varies substantially between runs on this host.

## First comparison

The workloads and sample counts follow [typed edges](2026-12-23-typed-edges.md).
The first candidate, `131afedcb`, includes typed interpreter and compiled
roots, borrowed pending roots and the buffer wrapper fix. Interpreter times
include startup and parsing. All printed values agreed.

| Script | Median ms | p95 ms |
| --- | ---: | ---: |
| property-polymorphic | 169.746 → 171.674 | 187.286 → 175.387 |
| string-concat | 68.440 → 69.417 | 80.319 → 72.587 |
| shape-branches | 17.910 → 18.797 | 19.662 → 21.913 |
| bigint-results | 21.214 → 22.032 | 22.127 → 23.724 |

The shape workload was slower in all six blocks. In a separate test with
eight kernel calls per process the shape and BigInt medians fell 1.18%
and 1.86%. Longer runs and short process latencies answer different
questions. These measurements do not isolate an individual allocation cost.

| Collection | p50 µs | p95 µs | p99 µs |
| --- | ---: | ---: | ---: |
| Full | 1404.854 → 1376.271 | 1741.375 → 1715.959 | 2553.083 → 2257.708 |
| Minor, 1 site | 59.458 → 61.333 | 86.083 → 99.750 | 163.709 → 179.875 |
| Minor, 1024 sites | 61.333 → 61.542 | 73.667 → 78.958 | 186.708 → 185.084 |

## Forwarding experiment

The single-site median increased in all 20 blocks. Roots have no parent.
The scavenger now inlines slot writeback, requires a parent for remembered
set work and shares the out-of-line evacuation algorithm. Each row gives
p50 / p95 / p99 in µs. All six process orders ran five times, giving 1500
minor pauses per site count and 900 full pauses per binary.

| Collection | Baseline | `131afedcb` | `a6dcb6324` |
| --- | ---: | ---: | ---: |
| Full | 1367.875 / 1663.291 / 2208.042 | 1369.063 / 1664.250 / 2016.459 | 1363.812 / 1650.542 / 1915.500 |
| Minor, 1 site | 57.584 / 62.459 / 139.083 | 60.209 / 64.625 / 155.250 | 57.500 / 85.750 / 173.292 |
| Minor, 1024 sites | 59.209 / 62.708 / 109.042 | 59.459 / 63.541 / 117.042 | 58.125 / 62.334 / 133.042 |

Both minor medians improved against `131afedcb` in 29 of 30 process
groups. Single-site p95 increased and both minor p99 values increased.

## Scoped frame registrations

The final pair includes the scavenger change and scoped registration of
queued frame inputs. ABBA BAAB order, no stress or verification. For each
[script](../scripts), append `engineKernel();` to the source and run
`otter --interpreter --timeout 0 -p`. Discard one warmup per binary,
then time 24 processes per binary. Check the printed value every time.
The p95 is the second slowest observation.

| Script | Baseline → final median ms | Change | p95 ms |
| --- | ---: | ---: | ---: |
| property-polymorphic | 164.709 → 165.667 | +0.58% | 176.586 → 178.073 |
| string-concat | 66.493 → 67.333 | +1.26% | 68.068 → 74.846 |
| shape-branches | 16.508 → 17.518 | +6.12% | 17.219 → 18.486 |
| bigint-results | 19.646 → 20.776 | +5.75% | 20.133 → 21.315 |

The [parallel_mark](../../crates/otter-gc/examples/parallel_mark.rs)
example measures the whole full pause with 96,000 live old objects.
[site_pauses](../../crates/otter-gc/examples/site_pauses.rs) measures minor
collections. The single-site p95 regression persisted. The full-pause tail
was lower in this pair. The baseline already includes the typed-edge work,
so this does not establish recovery relative to the earlier untyped version.

| Collection | Samples per binary | p50 µs | p95 µs | p99 µs |
| --- | ---: | ---: | ---: | ---: |
| Full | 960 | 1407.562 → 1388.771 | 2131.875 → 1868.500 | 2761.500 → 2477.917 |
| Minor, 1 site | 4000 | 57.834 → 57.917 | 62.959 → 81.708 | 141.083 → 147.750 |
| Minor, 1024 sites | 4000 | 59.541 → 58.667 | 65.417 → 67.167 | 165.916 → 149.542 |

For retired instructions use `/usr/bin/time -l` and repeat the invocation
of the kernel within one process. Discard a warmup and measure 12 processes
per binary in BAAB ABBA order. Wall time includes the timing utility.
The startup control evaluates `42`. The shape timing was particularly
variable, ranging from 35.6 to 74.9 ms on the baseline.

| Script | Calls | Median retired instructions, millions | Median wall ms |
| --- | ---: | ---: | ---: |
| Startup | 1 | 69.613 → 69.698 | 12.675 → 13.970 |
| shape-branches | 8 | 369.699 → 370.996 | 40.750 → 47.473 |
| bigint-results | 8 | 1275.138 → 1272.968 | 82.334 → 84.789 |
| property-polymorphic | 2 | 5482.879 → 5470.906 | 320.495 → 320.828 |
| string-concat | 3 | 2646.066 → 2642.690 | 172.521 → 173.637 |

## Separating startup and repeated work

In a separate run, call the kernel once to warm up, then use
`performance.now()` around a loop checking each result against the warmup.
Run all six binary orders four times. Each cell gives median / p95 in ms
for the complete timed loop across 24 processes. The final build was slower
than the baseline in 11 of 24 shape groups and 1 of 24 BigInt groups.

| Script | Timed calls | `e32883d0e` | `a6dcb6324` | `175d8fe9b` |
| --- | ---: | ---: | ---: | ---: |
| shape-branches | 24 | 58.163 / 60.355 | 58.519 / 72.364 | 57.909 / 59.876 |
| bigint-results | 12 | 94.376 / 106.750 | 93.696 / 107.687 | 92.368 / 93.835 |

Time two short commands externally, with one warmup per binary and all
24 orders twice. Each cell gives median / p95 in ms across 48 processes.

| Command | `e32883d0e` | `131afedcb` | `a6dcb6324` | `175d8fe9b` |
| --- | ---: | ---: | ---: | ---: |
| `--version` | 5.534 / 8.913 | 6.700 / 9.249 | 6.404 / 9.889 | 6.511 / 9.124 |
| `--interpreter --timeout 0 -p 42` | 11.167 / 12.157 | 12.405 / 12.888 | 12.383 / 13.337 | 12.383 / 13.074 |

The roughly 1 ms increase appears even on the version command. Its size
is comparable to the single-kernel regressions. The cause remains open.
The warmed loop results do not remove the short-process cost or the
single-site minor pause tail regression.

## Moving roots

On `175d8fe9b`, `quick_difftest.py` found no differences across 389 files.
The five cases below passed all 240 runs with verification enabled across
the interpreter, template and production modes. An earlier run including
`gc_root_register_spill_copy` was interrupted before replacing the executable
and is excluded from this count.

```sh
python3 scripts/dev/gc-stress.py target/release/otter benchmarks/results/typed-frames-20261223 \
  queued_input_aliases nested_callback_roots host_actual_roots \
  pending_typed_roots buffer_owner_roots --strides 1-16
```
