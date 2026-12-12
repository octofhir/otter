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
number of operations and measures a second fixed batch. The runner checks the
batch count and rejects missing counters. Validation runs between operations
and its time is recorded separately. Instructions, resident-set size and Darwin
physical footprint cover the whole process. Both memory metrics are peaks. The GC cases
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

To isolate JSON parsing from the geometry work in `geo-counties`, reuse its
Vega input. The throughput script warms up three times, parses the document
20 times, then fingerprints the final value outside the timed region.

```sh
python3 benchmarks/real-programs/prepare.py "$bench_cache" "$bench_out/parse" \
  "$bench_out/parse-lock.json" --json-parse "$bench_cache/us-10m.json"
python3 benchmarks/real-programs/compare.py "$bench_out/parse/json-parse.throughput.cjs" \
  --before /tmp/otter-before --after /tmp/otter-after --expect 642360:f02747
```

The main index gives each group 25% and averages the log time ratios of
validated pairs within each group. Coverage requires five successful rounds in
both phases and counts every scenario in the manifest. The warm and cold
memory indices are medians of the per-scenario footprint ratios. The four
historical controls and the real tsc CLI produce separate tables.

## A/B measurements and complete upstream suites

Pass `--before /path/to/frozen/otter` to `run.py` to insert the previous
binary into the rotation. Both builds use the same adapters, validation
hashes, input lock and memory counters. Use an empty output directory with
the prepared input lock when switching binaries.

`official.py` runs the complete Chromium Octane suite and the V8 Web Tooling
Benchmark CLI using the two Git clones above. The pinned Web Tooling bundle
comes from the upstream `gh-pages` branch. Fetch that branch if the clone is
shallow. There is no need to install the historical npm dependencies.

```sh
for suite in octane web; do
  python3 -B benchmarks/real-programs/official.py "$suite" \
    --before /path/to/frozen/otter --otter target/release/otter \
    --node "$(fnm exec --using=26 node -p process.execPath)" \
    --engines base otter node bun jsc --rounds 5 --timeout 1800 > "$suite.jsonl"
done
```

Each line records one fresh process with its input commit, entry and binary
SHA-256, timings, memory, counters, printed output and status. Both suites
use one entry file shared by all engines. Run either one directly with
the same command line as Node.

```sh
python3 -B benchmarks/real-programs/official.py web --prepare "$bench_generated"
python3 -B benchmarks/real-programs/official.py octane --prepare "$bench_generated"
otter "$bench_generated/cli.js"
node "$bench_generated/cli.js"
otter "$bench_generated/octane.cjs"
node "$bench_generated/octane.cjs"
```

Web Tooling uses the published bundle unchanged. Early tools and later
parsers share the same code budget. Octane's upstream `run.js` calls the
shell function `load`. The self-contained file includes the original scripts
and implements that function using `node:vm` on Otter, Node and Bun, and
`loadString` on JavaScriptCore. The upstream driver controls the load order.
The twelve application cases and the separate `tsc` CLI test also run
directly. Each process runs trusted local code. The compiler receives only
its usual project, output and formatting arguments on Otter, Node and Bun.
An older executable that needs extra permissions will record a failed trial.

For direct CLI comparisons, use the installed packages in the cache as a
project. The command runs the same unmodified entry, arguments and redirected
stdin on each runtime. It checks every byte of stdout against Node, including
the complete jQuery AST, minified Backbone and rendered Markdown. SemVer
filters the lockfile's versions. The TypeScript version check measures
startup only. The separate `tsc-zod` workload compiles the project.

```sh
python3 -B benchmarks/real-programs/npm_cli.py --cache "$bench_cache" \
  --before /path/to/frozen/otter --otter target/release/otter \
  --node "$(fnm exec --using=26 node -p process.execPath)" --rounds 8 > npm-cli.jsonl
```

For instance, run `otter node_modules/terser/bin/terser -c -m < input.js`
from the project root, or supply an absolute entry path from another directory.

Use `official.py --engines` to select a subset of engines for an upstream suite.
`--check` skips Darwin counters for diagnosis. The upstream suite runner
exits unsuccessfully for timeouts, missing or duplicate
metrics, invalid scores and incomplete suites. Compare medians of complete
runs only. Both upstream scores increase with speed. These suites calibrate
their work, so compare instruction counts on the fixed inputs of `run.py`.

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
