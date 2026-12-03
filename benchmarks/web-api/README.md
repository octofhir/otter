# Web API benchmarks

The HTTP suite runs the same flight API on Node's HTTP server, Express, Hono
with its Node adapter, and Fastify. Each of the four starts as both CommonJS and
ESM. The CommonJS project modules are emitted from the same source used by the
ESM project. Each entry loads the packages through its own module system.

The manifest fixes eight steady-state scenarios and one cold scenario for
each framework and module-system combination. Requests exercise a small JSON
response, lookup by ID, search and aggregation, valid and invalid batch
validation through Zod, two parallel upstream fetches, concurrent search,
and concurrent mixed traffic. The input contains 10,000 flight records from
the pinned Vega dataset. A separate portable track exercises search and valid
and invalid validation on identical bundles in Otter, system JSC, Node, and
Bun. The HTTP track uses the Node server API through all three eligible
runtimes.

## Run on macOS

Use Python 3.10 or newer, a release Otter binary, system JSC, Bun, and Node
26.14.0 installed through fnm. Run from the repository root. Use the intended release
binary in `--otter` if it is already built elsewhere.

```sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp benchmarks/web-api/package*.json "$work/"
(cd "$work" && npm ci --ignore-scripts)
flights_url=$(python3 -c 'import json; print(json.load(open("benchmarks/web-api/manifest.json"))["input"]["url"])')
curl -fLsS "$flights_url" -o "$work/flights-input.json"
cargo build --locked --release -p otter-cli --bin otter
PYTHONDONTWRITEBYTECODE=1 python3 benchmarks/web-api/run.py \
  --otter target/release/otter --otter-rev "$(git rev-parse HEAD)" \
  --work "$work" --input "$work/flights-input.json"
```

Use `--smoke` to check the HTTP scenarios before timing. The runner starts
both the API and its upstream fixture on random loopback ports. Otter receives
network access for loopback and read access to the scratch project.

Each trial starts a fresh server process so that a failing route cannot affect
another scenario. Cold time ends at the first complete lookup response. Warm
trials send a fixed warmup batch, then time a fixed request batch from an
external HTTP/1.1 client. Each client reuses its connection within a batch.
Fanout inputs use a local fixture with a fixed service delay of 2 ms. Throughput
and p95 include the client and network stack on the test machine. The driver
checks HTTP statuses and the SHA-256 of canonical JSON responses against
values independently computed from the input. Portable warm time measures JS
work before printing results, which the driver validates separately.

The runner uses five alternating rounds and two reversed rounds when measured
medians are within 10%. It prints medians, ranges, p95, peak physical footprint,
peak RSS, and compatibility coverage. Warm HTTP rows also report server CPU
time per request, combining user and system CPU across startup and the complete
trial and dividing by the cold, warmup and measured requests. Startup, protocol
failures, wrong results and
timeouts remain visible in the comparison. It verifies the package lock and
flight input and generates the request and output checksums before the first
timed run.

The raw rows and runtime metadata live in a temporary directory for the
duration of the run. The runner deletes that directory on exit and prints the
summary to standard output. The repository stores the workload and lockfile.

Use `--post --before /path/to/previous/otter` for the longer POST comparison.
It interleaves both Otter builds with Node and Bun on Hono CJS and ESM and
Fastify CJS, with 800 measured requests after 140 warmup requests and four
connections per engine. The fixed POST scenarios run all seven rounds,
including the two reversed rounds. The table prints process CPU and retired
instructions per request when macOS provides them.

## HTTP/2 resource comparison

Use the same scratch project to compare direct cleartext HTTP/2, Hono or
Fastify. A fixed Node client sends 2400 verified JSON GETs per round across
eight concurrent streams on one connection after a 150-request warmup.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 benchmarks/web-api/http2-bench.py \
  --otter target/release/otter --work "$work" --framework raw
```

Use `--framework hono` or `--framework fastify` for the packaged servers.
Pass `--before path/to/otter` to include another build in the alternating
order. The runner prints latency, throughput, CPU microseconds and retired
instructions per served request, plus peak RSS and physical footprint in MiB.
Server counters cover the whole process and exclude the Node load generator.

## Zod validation

Use the same scratch project to run the flight API's pinned Zod 3.25.76
validation against already decoded requests.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 benchmarks/web-api/zod-bench.py \
  --otter target/release/otter --work "$work" --input "$work/flights-input.json"
```

Pass `--before path/to/otter` for a paired comparison. Each engine runs the
same bundle for valid and invalid batches of 24 records. The driver checks
the status sum for both loops and verifies every fixture response against
the HTTP suite's independent oracle. Warm time covers 5,000 requests after
1,000 warmup requests. Process CPU, instructions and peak memory include
startup, warmup and response verification.

Add `--esm` to load the installed package through the module loader in
Otter, Node and Bun. The portable bundle remains available for system JSC.

To reproduce a longer run on the original flight records, pass
`--rounds 7 --warmup 3000 --count 18000 --raw "$work/zod-trials.jsonl"`.
The JSONL contains each command, status and metrics or diagnostic. Otter
resolves the application and installed packages using its normal module loader.


## Paired flight API and portable controls

On Darwin, install Python packages `h2==4.3.0` and `psutil==7.2.2` in a
temporary virtual environment. Prepare the npm work directory as above and
use the public inputs and generated scripts from the real-program suite.

```sh
python benchmarks/web-api/cycle.py --work "$work" --inputs "$bench_cache" \
  --generated "$bench_generated" --before "$baseline_otter" --after "$candidate_otter" \
  --out "$fresh_results"
```

Seven rounds rotate engines and reverse the last two orders. Both HTTP
protocols use the same framework routes, one persistent client per wave,
36 warmup requests and 120 measured requests. The first verified lookup
uses a separate connection. The input JSON text loads from a local project
module and is parsed during startup. Otter needs only loopback network
access. Each NDJSON line holds up to 64 Seattle weather observations.
Portable outputs are checked against Node 26 before accepting timings.
The raw JSON lines retain failures, warm server CPU microseconds per
request, peak RSS in bytes and individual request latencies.

Run `python cycle_report.py "$fresh_results/raw.jsonl"` from this directory
to print every engine, case and phase with its median and min–max range.

For a longer steady-state comparison, add `--steady-http` and use a fresh
output directory. This runs the Hono and Fastify CommonJS servers over
HTTP/1.1 with two persistent clients, 400 warmup requests and 1,200 timed
requests per GET or POST trial. Each response uses the same oracle as the
full suite. Server CPU covers the timed wave; the instruction count and peak
RSS cover the process lifetime. Pass `--intermediate LABEL BINARY` for each
additional Otter build that isolates one part of the patch. These builds
take turns in the same rotation with the same capabilities and oracle.
Add `--held-out` to switch to 20 different flight IDs and 32 records per
validation request. The default POST has 24 records.

To collect a native profile of the same server, use the prepared work
directory and choose a fresh directory for the Instruments trace:

```sh
python benchmarks/web-api/profile_server.py --otter "$baseline_otter" --work "$work" \
  --input "$bench_cache/flights-10k.json" --framework hono --route batch --out "$fresh_trace"
```

For HTTP/2 multiplexing, pass `--multiplex-h2` to `cycle.py`. The Node 26
client opens one h2c connection for eight concurrent streams. Each route
warms up for 600 requests and measures 2,400 more, with a fresh connection
for each phase. The Python driver checks the status and JSON body of every
distinct reply against the same oracle used for HTTP/1.1. Startup uses a
separate request and includes its response validation.

For a reverse-order repeat, pass `--reverse` to `cycle.py` with the same inputs, client count and round count, using a fresh output directory. The metadata records the order selection.

Pass `--catalog "$bench_cache/node_modules/typescript/lib/ja/diagnosticMessages.generated.json"`
to `cycle.py` for the localized HTTP/1.1 workload. Hono and Fastify serialize
64 diagnostic messages per page. The first and warmed GETs fetch actual pages.
The client rotates through twenty selections and checks the status and exact
UTF-8 response bytes against an independent Python oracle. The catalog
checksum and the hash of the generated local data module appear in metadata.

The warm interval records server RSS before and after the measured wave. `rssChangeBytesPerRequest` is the signed change in resident bytes divided by completed requests. The process peak appears separately in `rssBytes`.

For a short tuning loop, give `cycle.py` only `--after` and use `--route batch` to compare the current Otter with Bun on the validation route. The same status and response-byte checks run in this mode. Supplying `--before` also measures the baseline and the reference runtimes.

The driver records each failed trial in the raw JSONL, runs the remaining trials, and exits nonzero if any trial failed.
