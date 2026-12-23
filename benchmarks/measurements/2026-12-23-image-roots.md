# Typed image roots, payload borrows and value slabs

## Setup

macOS arm64, release CLI built with the lockfile, GC stress disabled
for all timed runs. Compare each candidate to a fresh run of the same
`4c5670345` baseline. Use the [paired summary](2026-12-23-image-roots.csv)
for all medians and nearest-rank tails. At 24 observations p95 is the
second slowest and p99 the maximum. Compare within a pair because system
load and launch times vary between series.

- `809727c75` seals integer cell constructors, validates restored roots,
  checks null payload borrows in release and scopes collector guards.
- `941fcf95e` also publishes initialized slab prefixes through exclusive
  borrows. It is the first timed candidate.
- The final candidate shares a cold null trap across payload accessors,
  inlines the borrow wrappers and reads cache eligibility and receiver
  shape together. It retains the null checks.

## Interpreter

Use the four [typed-edge workloads](2026-12-23-typed-edges.md) with
`--interpreter --timeout 0 -p`, appending `engineKernel();` to each file.
Check each completion against the baseline. Discard the first process
for each build and run six ABBA BAAB blocks, 24 observations per build.
Wall time includes startup and parsing.

For retired instructions use `/usr/bin/time -l`, three BAAB ABBA blocks
after warmup and multiple calls in a single process. Use two calls for
property-polymorphic, three for string-concat and eight each for
shape-branches and bigint-results. Startup runs evaluate `42`.

The first pair regressed on all four process medians. A rotating
four-build check isolated most of the extra instructions to the changes
between image validation alone and the addition of payload checks and
scoped guards. One property kernel took 2,771 million instructions with
image validation alone and 2,850 million at `809727c75`. Six shape kernels
took 302 and 310 million respectively. The same comparison with the slab
change yielded 2,849 and 310 million. This does not isolate individual
checks or instruction-cache effects.

An independent `809727c75` versus `941fcf95e` pair made 50,000 calls to
a function bound with three or eight copies of the same object. The
function adds the first three fields and the final positional argument.
Both builds returned 1,250,125,000. Medians were 21.81 → 21.90 ms and
21.86 → 21.93 ms. The corresponding p95 values decreased.

## Startup and pauses

For each build, copy the CLI and run `startup-image` on the copy.
Each embedded image occupied 2,146,965 bytes. Compare 48 invocations per
build after warmup for `42` and `String.fromCharCode(65, 0, 255).charCodeAt(2)`.
The first pair rose from 8.15 to 9.26 ms and 8.17 to 9.44 ms respectively.
A separate launch control also showed a higher median for `--version`
(7.34 → 9.05 ms through the timing utility). The entire observed startup
difference cannot be assigned to restoring roots.

For collector pauses, alternate the release examples in ABBA BAAB order.
Use eight blocks of `parallel_mark` and twenty blocks of `site_pauses`,
yielding 960 full pauses and 4,000 minor pauses per site count per build.
The first pair increased full p99 from 2,218 to 2,382 µs (+7.4%).
Minor p99 dropped at both site counts. The full workload uses leaves
and does not isolate root validation or tagged-edge tracing.

## Final comparison

The first wall-time comparison used a saved baseline and the build output.
The startup control prompted a second comparison using fresh copies of both
executables made by the same file-copy routine in sibling directories under
one temporary root. The image control used fresh copies in one directory.
All controls used the same executable contents as the corresponding first
pair. No launch overhead was subtracted. The table gives changes in process
medians and retired instructions relative to each paired baseline.

| Workload | First candidate | Final | Final, fresh copies | Final instructions |
| --- | ---: | ---: | ---: | ---: |
| property-polymorphic | +4.78% | +1.11% | −0.02% | +0.10% |
| string-concat | +1.81% | +2.28% | +0.26% | +0.24% |
| shape-branches | +9.06% | +8.05% | +0.84% | +0.92% |
| bigint-results | +6.95% | +6.61% | −0.05% | +0.16% |

The final property and shape instruction deltas fell from +2.84% and
+3.13% respectively. The remaining increases merit tracking. The original
final image comparison was 8.08 → 9.29 ms for `42` and 8.00 → 9.24 ms
for the string expression. With fresh copies `42` took 9.36 → 9.33 ms
with an image and 12.05 → 12.16 ms without one. The launch discrepancy
depends on the run setup. These observations do not establish its cause.

| GC workload | Final p50 µs | Final p99 µs | Fresh copies p50 µs | Fresh copies p99 µs |
| --- | ---: | ---: | ---: | ---: |
| Full | 1,372.69 → 1,377.90 | 2,240.71 → 2,469.04 | 1,377.12 → 1,377.23 | 2,492.92 → 2,157.46 |
| Minor, one site | 57.50 → 57.96 | 140.46 → 146.71 | 57.85 → 57.46 | 146.58 → 160.17 |
| Minor, 1,024 sites | 58.54 → 58.21 | 159.67 → 139.08 | 58.63 → 58.33 | 170.88 → 169.67 |

Full p99 changed direction between runs (+10.19%, −13.46%). One-site
minor p99 increased in both (+4.45%, +9.27%). The earlier full-GC tail
regression remains unresolved. Property p95 rose 5.75% in the fresh-copy
comparison even though its median was essentially flat.

## Correctness checks

The embedded-image stress runs at strides 1 through 16 covered five
programs at `809727c75`, four at `941fcf95e` and four in the final build.
Each ran in three modes. All 624 observations passed. The final set was
`keyed_coercion_roots`, `bound_prefix_roots`, `nested_callback_roots` and
`pending_typed_roots`. The unstressed differential run matched on all 390
programs. These targeted runs leave the exhaustive stress corpus untested.
