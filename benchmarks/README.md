# Benchmarks

Otter has two deliberately separate benchmark surfaces:

- `otter-engine-benchmark` provides controlled VM/runtime/JIT measurements for
  engine stabilization and optimization work.
- The checked-in suite runners exercise recognized JavaScript workloads after
  an engine change clears its focused gates.

The current engine baseline does not install packages or bootstrap Node/Web API
surfaces. ARES-6, Web Tooling, and yt-dlp/ejs remain useful compatibility and
macro-performance suites, but they are outside the engine-only baseline.

## Recorded investigations

The [2026-09-20 GC/JIT investigation](measurements/2026-09-20-gc-jit.md)
records the retained-allocation stress matrix, JIT kernel comparisons and
validation scope. These are local development measurements, not a published
clean-commit baseline.

## Current result contract

Every engine benchmark command writes one machine-readable JSON record. There
is one live format: changes are intentionally breaking and land together with
the runner, fixtures, tests, and this documentation. There is no compatibility
reader or legacy output mode.

Primary and secondary metric sample arrays match `sampling.sampleCount`.
Run-level diagnostics instead use one raw value with the `single` statistic;
they are never ranking inputs and need not fabricate one copy per timed sample.

A record is scoreable only when the workload completes successfully, its
semantic result is validated, and it contains a primary metric. Baseline
eligibility is stricter: provenance must report a clean worktree and the
capture must use a release build. A dirty but otherwise valid observation can
remain scoreable for local investigation, but it is never baseline-eligible.
Failed, timed-out, unavailable, and unvalidated observations remain explicit
and non-scoreable. `timeoutMs` stays null unless that exact timeout was enforced
by the process producing the record.

The former Phase 0 evidence and dashboard are historical artifacts, not inputs
to the current baseline. A current baseline is published only through the
clean-commit capture workflow below.

## Engine benchmark binary

Build or run the focused harness with the `engine` feature:

```bash
cargo build --release -p otter-benchmark --features engine \
  --bin otter-engine-benchmark
```

Tier choice is explicit whenever a workload permits tier selection:

- `interpreter` runs without native compilation.
- `template` uses the production template compiler only.
- `production-tiered` uses the current production tier policy.

`call`, `kernel`, and `module` require `--jit-tier` and always exercise the
production cost policy for that tier. `jit-compile` requires `--compile-tier
template|optimizing` and one or more explicit numeric `--argument` values.
`memory` always measures the interpreter with a post-run full GC.
`idle-memory` aggregates fresh-process interpreter runtimes at a forced-full-GC
idle boundary.

### JavaScript kernel corpus

Engine-only JavaScript kernels live in `benchmarks/scripts/`. Each file is a
plain script that declares one global, zero-argument `engineKernel` function.
Loading and compiling the file, compiling the invocation stub, and evaluating
top-level fixture setup happen outside measured samples. A measured sample
executes the precompiled global lookup and `engineKernel()` call, and accepts
only the exact finite `Number` listed below. Kernels must not read clocks,
print output, access the filesystem, install packages, or depend on host APIs.

| Fixture | Engine signal | Exact result |
| --- | --- | ---: |
| `method-call-monomorphic.js` | Stable receiver shape and monomorphic method dispatch | `500003500000` |
| `branch-phi.js` | Alternating control flow and numeric value merge | `-6000000` |
| `boxed-double-property.js` | Repeated double-valued object property loads | `4000000` |
| `dense-array.js` | Repeated dense indexed array loads | `5234688` |
| `array-fill-numeric.js` | Borrowed Array fill over a fixed Uint8Array beyond the former span ceiling | `33554447` |
| `typed-array-fill.js` | Native Uint8Array fill with alternating values and endpoint validation | `8388625` |
| `typed-array-copy-within.js` | Two overlapping 8 MiB byte moves with changing boundary checks | `8388622` |
| `typed-array-reverse.js` | Two complete 8 MiB reversals with boundary validation | `8388622` |
| `numeric-leaf.js` | Repeated calls into a straight-line eight-operation Number leaf | `-700000` |
| `math-intrinsics.js` | Guarded `Math.abs` / `max` / `min` methods with Int32 operands | `2200000` |
| `math-explicit-calls.js` | Separate method lookup and Int32 argument evaluation through `CallWithThis` | `2200000` |
| `derived-constructor.js` | Fixed-arity derived construction, `super()` linkage, initialized `this`, and result property reads | `10000200000` |
| `spread-call-family.js` | Plain calls, base/derived/`super()` construction, and stack-owned default-Array spread collection | `15000750000` |
| `typed-runtime-boundary.js` | Stack-owned scalar queries, static value loads, class heritage checks, and computed function naming | `10000400000` |
| `string-concat.js` | Allocating primitive concat with a tagged result live across the second safepoint | `600000` |
| `typed-parameter-loop.js` | Int32 parameter guards, loop phis, checked arithmetic, and OSR | `300000` |
| `upvalue-call-families.js` | Closure-backed plain, method, and base-constructor linkage with stack-owned upvalues | `15000450000` |
| `base-construct-receiver.js` | Pre-shaped fixed, spread, and derived/super receiver preparation with two own fields | `15001950000` |
| `arith-exit-repair.js` | Int32 negation producing `-0` and an accumulator leaving Int32, repaired by one widening recompile | `150000` |
| `polluted-feedback.js` | Relational and additive sites that saw `undefined` once per call, run as baseline operations inside optimized code | `4287494` |
| `mixed-relational.js` | A relational site whose right operand is always a String, run as a baseline operation without declining the function | `4787500` |

Run one fixture per isolate. Warmups and measured samples reuse that isolate
and the same precompiled invocation stub, but every invocation must return the
same exact result. The fixtures contain no timers or validation output; the
harness owns timing, tier selection, sampling, and checksum validation.

Each kernel record also emits the complete `JitRuntimeStats` delta from after
fixture setup through the last measured sample as informational `jit-*`
diagnostic counters. The before/after snapshots are outside timed samples,
include warmup tiering, and retain explicit zeroes so interpreter runs prove
that no native work occurred. Generated template and optimizing entries,
returns, throws, and cold deopts remain separate from VM-entered optimizer
activity. Stable-link health is explicit through
`jit-caller-invalidations`, `jit-cold-entry-resolver-misses`,
`jit-to-rust-call-transitions`, and `jit-code-generations`; compare those with
`jit-generated-calls` to distinguish native residency from compile churn.
The pre-shaped constructor kernel additionally requires zero measured
`StoreProperty` stubs/misses across fixed, spread, and generated-super bodies;
its bounded reentrant remainder is cold tier/class setup rather than a
per-receiver transition.

The same snapshot window reports `vm-work-units`, `vm-bytecode-calls`,
named-property load-IC hits, misses, and installs, plus retained ordinary-call
observations. Final mono/poly/megamorphic call-site counts describe the bounded
feedback state. One-time module diagnostics report bytecode compile time, exact
serialized bytecode size, and static opcode count. Kernel records also measure
each actual tier-up compiler-hook invocation from fixture setup through the
last measured sample:
`jit-compiler-wall-time-total` and `jit-compiler-wall-time-max` report cold
compiler latency, `jit-emitted-code-*` reports every successful generation,
and `jit-resident-code-*` reports unique executable objects still owned after
the last sample. These values are diagnostic rather than ranking inputs:
counter totals cover all warmup and measured invocations, while compile and
layout values describe the prepared module or tiering lifetime once.

Kernel GC diagnostics use the same warmup-plus-measurement window, with both
snapshots outside timed samples. `gc-allocated-cells` and `gc-allocated-bytes`
count managed allocations after fixture setup; `full-gc-cycles` and
`minor-gc-cycles` count collections. `full-gc-pause-time-total` and
`minor-gc-pause-time-total` retain separate cumulative nanosecond deltas: a full
collection includes a minor collection, so these durations must not be added.
Minor root scans, slot updates and remembered-set scanning counters explain
collection work and moving-value activity. These diagnostics are totals, not
per-sample durations, and do not include Rust allocator or external backing-store
allocations.

```bash
cargo run --release -p otter-benchmark --features engine \
  --bin otter-engine-benchmark -- \
  kernel --source benchmarks/scripts/method-call-monomorphic.js \
  --function engineKernel --expected 500003500000 \
  --jit-tier production-tiered --samples 20 --warmup 3
```

### Retained allocation during constructor preparation

The fixed-argument and spread-constructor moving-GC fixtures also supply
production kernels. Each kernel retains **200,000 objects and their strings**
inside an observable prototype getter, checks the surviving argument, receiver
prototype, and retained-object count, and returns exactly `200000`. Every kernel
invocation includes the fixture's 5,000 constructor warmup calls. Emission wraps
the shared correctness source directly, so there is no second fixture to keep
in sync and results use the existing engine benchmark record format.

Generate both kernels into the ignored local-results directory:

```bash
cargo build --release -p otter-benchmark --features engine \
  --bin otter-allocation-probe --bin otter-engine-benchmark
mkdir -p benchmarks/results/reentrant-allocations
target/release/otter-allocation-probe emit-kernel construct \
  > benchmarks/results/reentrant-allocations/construct.js
target/release/otter-allocation-probe emit-kernel spread \
  > benchmarks/results/reentrant-allocations/spread.js
```

Measure production performance with `OTTER_GC_STRESS` unset. Run each source
through the standard kernel command; the default emission count stays 200,000
even when a correctness run uses a smaller count:

```bash
target/release/otter-engine-benchmark kernel \
  --source benchmarks/results/reentrant-allocations/construct.js \
  --function engineKernel --expected 200000 \
  --jit-tier production-tiered --samples 5 --warmup 1
target/release/otter-engine-benchmark kernel \
  --source benchmarks/results/reentrant-allocations/spread.js \
  --function engineKernel --expected 200000 \
  --jit-tier production-tiered --samples 5 --warmup 1
```

The diagnostic probe additionally runs one complete script per process:
`otter-allocation-probe construct|spread
interpreter|template|production [allocations]`. Use sizes `1000`, `10000`,
`50000`, and `200000` with `OTTER_GC_STRESS` unset or set to `16`, `4`, or `1`.
Its JSON contains elapsed script time, JIT compilation time, cumulative GC
pause times, and before/after runtime counters. These diagnostic measurements
include frontend compilation and are separate from the kernel ranking metric.
The probe lives in the benchmark crate so its focused build does not compile
the runtime integration-test dependency graph.

### Natural GC service and retained components

`otter-resource-probe` (`--features engine`) records actual bounded collection
service and exports Chrome Trace Event JSON after capture. It loads the unchanged
classic init source once and invokes the same rooted JavaScript callable for
warm and captured work, with an exact finite numeric checksum. Retention and
release scripts require paired expected completions; the trace path must be fresh.
Full service includes its own nested minor service and trigger accounting.
MarkStart contains one preparatory minor collection and root shading; subsequent
concurrent work and the later Full service are separate. Cycle reconciliation
includes nested minors in both outer kinds. Overflow, incomplete capture, split
phases and collector failure remain explicit failures. Quantiles use nearest rank
on individual records; missing classes have null values rather than zero pauses.

Baseline, retained and released snapshots follow separate successful forced
full collections outside natural capture. RSS, reconciled live GC-cell bytes,
allocated spaces and off-slot reservations remain distinct components. This
probe does not claim an equivalent Bun whole-mutator boundary or a matched
GC-owned external footprint. See the
[GC observation workflow](../docs/site/src/content/docs/engine/gc-observation.md).
Capture still needs the normal externally enforced watchdog, exact source and
binary identities, repeated rotated process blocks, paired controls and idle
native host; its result alone is not a competitive score.

### Call execution

The call workload is parsed and lowered before sampling. Every warmup and
measured execution validates the returned sum.

```bash
cargo run --release -p otter-benchmark --features engine \
  --bin otter-engine-benchmark -- \
  call --kind bytecode --arity 4 --jit-tier production-tiered \
  --iterations 100000 --samples 20 --warmup 3
```

Direct calls wider than the active bytecode format must be recorded as
non-scoreable failures. Do not rewrite them into a spread-call workload.

### JIT compilation

The compile fixture calls the target function directly with the declared
numeric arguments, seeds feedback, then retains the final measured machine-code
artifact. Feedback seed calls stay in the interpreter so a hot loop cannot OSR
before its complete body has updated the snapshot. The harness installs the
exact measured object through an isolate-local validation
hook, enters it with the same direct arguments, and checks the result before
emitter samples are accepted. Source parsing, bytecode lowering, feedback
seeding, snapshot construction, the untimed backend artifact proof, and
compiler-hook construction remain outside the timer; emitter work and
executable-buffer finalization remain inside it.

Numeric CLI arguments use the VM's canonical JavaScript Number representation:
an exact signed 32-bit integer is passed as Int32, while fractions, values
outside that range, and negative zero remain Float64. The printed decimal is
therefore not a hidden request to force every argument into Float64.

```bash
cargo run --release -p otter-benchmark --features engine \
  --bin otter-engine-benchmark -- \
  jit-compile --source benchmarks/fixtures/engine/jit-compile.js \
  --function engineJitTarget --expected 33 --compile-tier template \
  --argument 1 --argument 2 \
  --samples 100 --warmup 10
```

The optimizing scalar-leaf row exercises the same optimizing pipeline as
every other function. Before accepting optimizing samples, an untimed compile
of the same snapshot must produce the graph tier's `optimized-ir.txt`
artifact; the validation hook then executes the exact measured code object.
The validation marker records `backend=otter-graph`. There is no
backend-selection benchmark parameter.

### Managed memory

The memory workload uses fresh interpreter isolates. Its execution timer covers
JavaScript execution; wall time also includes one post-run forced full GC.
Allocation and cumulative pause deltas exclude bootstrap, and retained heap is
sampled only after full reconciliation.

```bash
cargo run --release -p otter-benchmark --features engine \
  --bin otter-engine-benchmark -- \
  memory --iterations 1000000 --samples 5
```

### Idle runtime memory

`idle-memory` launches every raw sample as a separate copy of the current
release benchmark executable. Each child constructs one interpreter-only
`Runtime`, executes an empty script turn (whose normal runtime boundary drains
microtasks), proves that no timer callbacks or host-settlement promises remain,
forces a full GC, and waits through a controlled idle window.

The parent measures startup from process spawn until the child publishes its
post-bootstrap marker. The child records current process RSS after bootstrap,
after full GC, and at the end of the idle window; it also records full-GC
cycles and pause time, retained/live heap, allocated managed-heap bytes,
managed page capacity, off-heap reservations, and the exact measured
executable size. Metrics are emitted only when the host exposes a real RSS
reading. The sysinfo process table is initialized before runtime construction,
so its benchmark-only bookkeeping remains stable across all three RSS phases;
ordinary runtime construction does not enable a sampler, lock, or diagnostic
heap walk.

```bash
cargo run --release -p otter-benchmark --features engine \
  --bin otter-engine-benchmark -- \
  idle-memory --idle-ms 250 --samples 5
```

### Module graph

`--runtime-reuse fresh-per-sample` gives every measured graph execution a fresh
runtime. `--runtime-reuse reused-across-samples` validates one runtime during
warmup and then reuses it for measured executions. In both modes the graph is
resolved, loaded, parsed, compiled, linked, and executed again; runtime reuse is
not a module cache hit. Fresh-per-sample warmups also construct, validate, and
discard a new runtime each time; they stabilize process/CPU state without
warming a runtime or module cache used by measured samples.

```bash
# Fresh runtime per sample.
cargo run --release -p otter-benchmark --features engine \
  --bin otter-engine-benchmark -- \
  module --entry benchmarks/fixtures/engine/module-entry.mjs \
  --jit-tier production-tiered --runtime-reuse fresh-per-sample \
  --samples 20 --warmup 5

# One persistent runtime after validated warmup.
cargo run --release -p otter-benchmark --features engine \
  --bin otter-engine-benchmark -- \
  module --entry benchmarks/fixtures/engine/module-entry.mjs \
  --jit-tier production-tiered --runtime-reuse reused-across-samples \
  --samples 20 --warmup 5

# Package-import-map resolution without a generated node_modules tree.
cargo run --release -p otter-benchmark --features engine \
  --bin otter-engine-benchmark -- \
  module --entry benchmarks/fixtures/engine/package/entry.mjs \
  --jit-tier production-tiered --runtime-reuse fresh-per-sample \
  --samples 20 --warmup 5
```

The package fixture resolves `#engine-dep` through its checked-in
`package.json#imports` map.

## External command recorder

`otter-benchmark` wraps one child process in the same live result contract. It
records the complete recorder invocation, a real child exit code when one
exists, and the exact enforced timeout. The default path uses
`Command::output`; timeout polling and RSS sampling stay opt-in.

```bash
cargo run --release -p otter-benchmark --features rss -- \
  --suite comparison --name otter-richards \
  --surface cli-process --jit-policy production-tiered \
  --validation-marker 'Richards:' \
  --build-profile release --timeout-ms 45000 --rss-sample-ms 100 -- \
  target/release/otter run benchmarks/scripts/richards.js
```

`--build-profile` is an explicit assertion about the measured executable, not
the recorder itself. Omit it for external binaries whose build profile cannot
be verified; the record then uses `unknown` and cannot enter a checked-in
baseline. When RSS is enabled, the requested cadence is preserved in the
reserved `recorder.rss-sample-ms` benchmark parameter. A timeout also bounds
pipe collection, so descendants retaining inherited output descriptors cannot
keep the recorder alive past the declared wall cap.

## Capturing a baseline

The baseline driver owns one fixed, ordered 36-case engine matrix: bytecode
calls at arity 0 and 4 across all tiers, the extracted host call across all
tiers, five JavaScript kernels across all tiers, one existing template compile
row, template and optimizing numeric-leaf compile rows, forced-full-GC
allocation churn, fresh-process idle runtime memory, fresh and reused module
runtimes across all tiers, and isolated package-import resolution. It runs
serially and does not install packages, enable Web/Node surfaces, or start a
profiler.

Capture from a clean commit with the release driver:

```bash
cargo run --locked --release -p otter-benchmark --features engine \
  --bin otter-engine-baseline -- capture
```

`capture` builds the release engine binary with `--locked`, rechecks the same
clean HEAD, and writes raw stdout/stderr, exact benchmark records, an
unversioned manifest, and a derived summary below the ignored
`benchmarks/results/` directory. Every child therefore continues to report
`dirty: false`. The default 120-second outer watchdog exists only in
`capture.json`; child records keep `sampling.timeoutMs: null` because the
engine process itself did not enforce that timeout. An outer timeout preserves
raw evidence and prevents publication; it never fabricates a benchmark
record.

The driver rejects `OTTER_JIT*`, `OTTER_GC*`, and `RUST_LOG` overrides so the
recorded configuration remains the complete performance policy. A capture is
publishable only when all 36 exact commands returned zero, every result passes
the live contract, every result is clean/release/baseline-eligible, and commit,
platform, toolchain, argv, configuration, and sampling protocol remain
identical to the fixed matrix.

Publish the successful ignored capture explicitly:

```bash
cargo run --locked --release -p otter-benchmark --features engine \
  --bin otter-engine-baseline -- publish \
  --capture benchmarks/results/engine-<commit>-<timestamp>
```

`publish` revalidates every byte and regenerates the summary before installing
the one current `benchmarks/baseline/` directory. An existing current baseline
is moved to ignored staging and restored if installation fails; a successful
publication removes it. The command refuses an incomplete capture,
changed/dirty HEAD, edited summary, non-scoreable row, legacy tier, or
mismatched provenance. There is no format generation, compatibility reader, or
fallback to archived data.

Raw logs and local captures belong under `benchmarks/results/`, which is
ignored by git. A curated baseline must retain non-scoreable observations
rather than silently dropping them, and its Markdown summary must be derived
from the same machine-readable records.

The opcode inventory prints the canonical schema as a JSON array in opcode
byte order. Each row includes `op`, `byte`, `operand_shape` (register roles and
pool references), `successor_shape`, `exception_successor_shape`, conservative
`effects`, `baseline` and `optimizer`. Relative targets count instructions from
the next logical PC.

```bash
cargo run -p otter-bytecode --bin opcode-audit
```

## External suites

| Suite | Runner | Signal |
| --- | --- | --- |
| V8 v7 | `benchmarks/run-v8-v7.sh` | Classic language/runtime throughput; higher is better. |
| Octane | `benchmarks/run-octane.sh` | Larger historical V8 workloads; higher is better. |
| ARES-6 | `benchmarks/run-ares6.sh` | Compiler/parser/runtime workloads; lower ms is better. |
| Web Tooling Benchmark | `benchmarks/run-web-tooling.sh` | Babel/Terser/Acorn bundles; lower ms is better. |
| yt-dlp/ejs | `benchmarks/run-ejs.sh` | TypeScript/ESM parser-transform workload; lower ms is better. |

Downloaded checkouts and generated bundles live under
`benchmarks/.suite-cache/` and are ignored by git.

```bash
# Fast suite smoke after focused engine gates.
just bench

# Full or selected suites.
benchmarks/run-v8-v7.sh
benchmarks/run-v8-v7.sh richards regexp
benchmarks/run-octane.sh
benchmarks/run-octane.sh richards crypto splay
benchmarks/run-ares6.sh air basic
benchmarks/run-web-tooling.sh --only babel
benchmarks/run-ejs.sh
```

The [real-program runner](real-programs/README.md) prepares a single entry
for each complete suite. Run `otter octane.cjs` or `otter cli.js` with the
same arguments as Node. For a shell-style driver that explicitly loads
multiple source files in one realm, the older V8 v7 and Octane scripts use
the following form.

```bash
otter run base.js richards.js run-driver.js
```

## Fixed-work process comparisons

On an idle macOS host, compare preserved binaries on the same generated
fixtures without running Cargo or a profiler concurrently:

```bash
python3 -B scripts/dev/fixed-work.py benchmarks/results/<fresh-directory> \
  --otter benchmarks/results/<candidate>/bin/otter \
  --reference-otter benchmarks/results/<reference>/bin/otter \
  --engines otter-reference otter node bun --runs 5 --warmup 1
```

Each measured round rotates the engines and launches fresh processes; excluded
warmups do not retain JIT state. This measures end-to-end fixed work, not
steady-state throughput. The runner keeps raw stdout and `time -l` reports,
validates exact stdout, and reports distributions for instructions, peak RSS,
CPU time and elapsed time. `real_seconds` has the system tool's resolution;
`launchToExitSeconds` uses a monotonic clock around process launch and blocking
wait, including the `time` wrapper. Their measurement windows differ.

The generated Script fixtures require Bun's disclosed indirect-eval loader.
Silent stdout alone cannot prove a workload's result; fixtures need internal
validation or a printed deterministic checksum. Inputs must be identical
across engines and rounds. Preserve both binaries and rerun both when correcting
a fixture; an earlier measurement with different input is historical evidence.

Any missing engine or counter, mismatch, timeout, or changed input/binary/tree
makes the capture non-scoreable. Binary and source hashes are recorded
separately: the current tree does not prove a preserved binary's source or build
profile. Dirty-tree investigation is never eligible as a published baseline.
Retained memory, GC pause distributions and warm throughput require their own
harnesses.

Engine memory measurements preserve `full-gc-pause-time-total` and
`minor-gc-pause-time-total` as separate raw samples. A full collection includes
its initial minor collection, so adding these counters double-counts that
phase. Historical `gc-time` records cannot be split retrospectively. The
`memory` and `idle-memory` workloads use the interpreter; their retained-heap
results do not establish native-frame root retention.

## Persistent fixed-work comparisons

The seven complete immutable JavaScript anchors live in
`benchmarks/fixtures/fixed-work/`. Their content hashes match the original
fixed-work fixtures. Prepare every anchor with the OXC-based generator:

```bash
cargo build --locked --release -p otter-benchmark --features warm-harness \
  --bin otter-warm-harness
target/release/otter-warm-harness prepare \
  --anchors benchmarks/fixtures/fixed-work/anchors.json \
  --out benchmarks/results/<fresh-prepared-directory> --warmups 3 --samples 5
```

Each output is a classic Script in one persistent realm. Original definitions,
data and algorithms retain their source bytes. A common loader establishes
the same shell environment for Bun and Node. The generator captures
`process.hrtime.bigint` before benchmark globals can shadow host helpers;
the complete original driver and its inner integrity checks run between the
timestamps. Setup, deterministic reset, outer checks, formatting and output
run outside that window. The manifest identifies copied source spans,
decoded dynamic source, input hashes and exact useful-work counts.

Capture a successful frozen-source build manifest containing release Otter,
checked Otter and the release `otter-warm-harness` validator. Before timing,
validate complete originals and generated persistent invocations in all four
execution modes. Supply the predeclared matrix with the original anchor hashes:

```bash
python3 -B scripts/dev/fixed-work-semantics.py benchmarks/results/<fresh-semantics> \
  --prepared benchmarks/results/<prepared-directory> --matrix <matrix.json> \
  --otter <release-otter> --jitless <checked-otter> \
  --validator <release-otter-warm-harness> --build-manifest <build.json> \
  --bun <native-bun> --node <native-node>
python3 -B scripts/dev/fixed-work-warm.py benchmarks/results/<fresh-warm-capture> \
  --prepared benchmarks/results/<prepared-directory> --matrix <matrix.json> \
  --semantic-manifest benchmarks/results/<semantics-directory>/semantics.json \
  --otter <release-otter> --validator <release-otter-warm-harness> \
  --build-manifest <build.json> --bun <native-bun> --node <native-node> --rounds 5
```

Crypto's ciphertext oracle is frozen only after independent complete original
runs agree. The semantic phase validates all excluded warmups and measured
invocations; those durations are diagnostic and cannot become speed samples.
Both drivers retain all seven required cases and missing or failed engines.
The warm driver refuses a changed source, script, oracle, loader, validator,
matrix or executable, unproved release build, active Cargo/rustc process or
diagnostic/stress environment. A process-group watchdog bounds each execution.

Competitive capture requires native macOS AArch64 or native Linux x86_64 and
three whole-host idle observations before each engine block. Five independent
process rounds each contain three excluded warmups and five measured full
invocations. Engine block order rotates by case and round. Raw dependent
invocations remain available; empirical spread and comparisons use independent
process-block medians. Overlap requires fresh captures with 15 then 30 rounds.
No slow observation is discarded. Complete timing coverage alone does not
establish per-case victory, retained memory, RSS, startup or GC distributions;
those require their separately declared measurements.

## Historical artifacts

These files preserve evidence at their captured commits. Their paths, commands,
tier names, and data formats are unsupported and must not be treated as the
current benchmark contract:

- [`archive/PHASE0_BASELINE.md`](archive/PHASE0_BASELINE.md)
- [`archive/PERF_DASHBOARD-2026-07-16-69988580.json`](archive/PERF_DASHBOARD-2026-07-16-69988580.json)
- [`archive/RESULTS-2026-07-09.md`](archive/RESULTS-2026-07-09.md)
