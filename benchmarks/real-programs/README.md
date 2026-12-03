# Real-program comparison

The benchmark requires macOS system JavaScriptCore, a release `otter` binary,
Bun, Python 3.10 or newer, and Node 26.14.0 installed through fnm. The harness
resolves Node through fnm once and invokes the resolved binary directly so the
version manager adds no per-trial cost.

From the repository root, prepare the public sources and locked packages. If
the benchmark-suite checkouts already exist, reuse them.

```sh
git clone https://github.com/v8/web-tooling-benchmark benchmarks/.suite-cache/web-tooling-benchmark
git clone https://github.com/chromium/octane benchmarks/.suite-cache/octane
bench_cache=/tmp/otter-map-public
bench_generated=/tmp/otter-map-generated
bench_out=/tmp/otter-map-result
mkdir -p "$bench_cache" "$bench_out"
cp benchmarks/real-programs/package*.json "$bench_cache/"
npm ci --ignore-scripts --prefix "$bench_cache"
python3 benchmarks/real-programs/prepare.py "$bench_cache" "$bench_generated" "$bench_out/input-lock.json"
```

Preparation reads Git inputs at their recorded commits and downloads public
release tarballs and data files if absent. The first preparation records every
input, bundled dependency and generated script in the output lock. Reusing
that lock checks all hashes. The runner derives its output oracle from Node 26 before timing and saves
it in the result directory for subsequent rounds.

```sh
fnm install 26.14.0
cargo build --locked --release -p otter-cli --bin otter
python3 benchmarks/real-programs/run.py \
  --otter target/release/otter --otter-rev "$(git rev-parse HEAD)" \
  --cache "$bench_cache" --generated "$bench_generated" --out "$bench_out"
python3 benchmarks/real-programs/summarize.py "$bench_out"
```

A rerun with the same binaries resumes missing trials in the specified
directory. Use a fresh results directory when comparing builds. On systems
that restrict the Darwin counters, the process needs access to
`/usr/bin/time -l` for RSS and peak physical footprint. The remaining toolchain
and runtime flags are recorded in `environment.json` and per trial.

Cold time is captured at the first validated-result line in a fresh process.
The CLI has a file manifest instead of a result line, so its clock ends when
the process exits. A warm trial starts one fresh process, warms it with a fixed
number of operations and measures a second fixed batch. Validation time is
recorded separately from warm operation time. Resident-set size and Darwin
physical footprint are high-water marks for the whole process. The GC cases
keep the same bounded number of previous generations on every runtime.

For parser tuning, prepare one Acorn input directly. The throughput driver
warms up with 12 parses, times 360 more, then fingerprints the final AST.
The cold driver parses and fingerprints the same input once. Each timing
process checks its output against the supplied fingerprint.

```sh
python3 benchmarks/real-programs/prepare.py "$bench_cache" "$bench_out/streams" \
  "$bench_out/streams-lock.json" --acorn-input crates/otter-web/src/web_streams.js
python3 benchmarks/real-programs/compare.py "$bench_out/streams/acorn-jquery.throughput.cjs" \
  --before /tmp/otter-before --after /tmp/otter-after --expect 434682:526ca5f2 \
  --node "$(fnm exec --using=26 node -p process.execPath)" \
  --jsc /System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc
```

The main index gives each group 25% and averages the log time ratios of
validated pairs within each group. Coverage requires five successful rounds in
both phases and counts every scenario in the manifest. The warm and cold
memory indices are medians of the per-scenario footprint ratios. The four
historical controls and the real tsc CLI produce separate tables.

To reproduce the independent diagnostics for a scenario, use a new scratch
directory per trace. Instruments samples and machine maps must come from the
same Otter process.

```sh
python3 benchmarks/real-programs/profile.py target/release/otter \
  "$bench_generated/pako-movies.warm.cjs" /tmp/pako-profile "$bench_out/pako-profile"
```

Two additional fixed-input programs exercise APIs used by applications.
The SemVer program resolves declared dependency ranges against installed
versions in an npm lockfile. The Pako Web program uses the runtime's
TextEncoder and TextDecoder and verifies exact decompression. The portable
Pako program in the main suite runs Pako's JavaScript codec on every engine.
The standalone JavaScriptCore shell can run that portable version.

```sh
python3 benchmarks/real-programs/prepare.py "$bench_cache" "$bench_out/semver" \
  "$bench_out/semver.lock.json" --semver-lock benchmarks/web-api/package-lock.json
python3 benchmarks/real-programs/compare.py "$bench_out/semver/semver-lock.throughput.cjs" \
  --before /tmp/otter-before --after /tmp/otter-after --expect 13589:d9de8ac8
python3 benchmarks/real-programs/prepare.py "$bench_cache" "$bench_out/pako-web" \
  "$bench_out/pako-web.lock.json" --pako-input "$bench_cache/movies.json"
python3 benchmarks/real-programs/compare.py "$bench_out/pako-web/pako-web.throughput.cjs" \
  --before /tmp/otter-before --after /tmp/otter-after --expect 180220:deb66a31
```

Pass the same `--iterations 14000` to preparation and comparison for a
sustained fixed-input run. The driver checks the observed batch size.

The paired `compare.py` driver writes JSONL to stdout. It records failures,
timeouts and incorrect fingerprints alongside successful rounds and exits
with a nonzero status if any trial failed. Check the status before aggregating
times. Use `--reverse` to repeat a close comparison with the opposite engine
order. The optional `--node` and `--jsc` arguments run the identical input
under those binaries.

The installed TypeScript package also provides real localized diagnostic
catalogs. Prepare the same paged JSON workload from a catalog object using
the following command. Change the locale to `zh-cn` or `de` for the independent
inputs. The lock records the original catalog bytes and generated programs.

```sh
python3 benchmarks/real-programs/prepare.py "$bench_cache" /tmp/otter-ja /tmp/otter-ja-lock.json \
  --json-messages "$bench_cache/node_modules/typescript/lib/ja/diagnosticMessages.generated.json"
```

Omit `--before` to run a single prepared script against Bun with only the current Otter build. Add `--node` or `--jsc` when needed.
