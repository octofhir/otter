# JSON array parsing on Apple M1

The starting point was the working tree at `13ed6584710b72204b3328d7ca90583469821dbb`,
including existing uncommitted changes. Both builds used `cargo build --release -p otter-cli`
on macOS 26.5 arm64. The candidate changed the iterative parser, numeric conversion,
temporary buffer reuse and nursery allocation of numeric arrays.

## Real inputs

Six fresh processes per engine per workload. Even rounds ran before, after,
Node 24.16.0, Bun 1.4.3. Odd rounds ran in reverse. The table gives medians.
Time covers a single operation averaged across each timed batch. Darwin
`/usr/bin/time -l` counters cover the entire process, including startup,
warmup and validation. Compare instruction counts within each workload only.

| Workload | Engine | ms/op | M instructions | Peak footprint MiB | Max RSS MiB |
|---|---|---:|---:|---:|---:|
| Parse US map | Otter before | 10.454 | 2140 | 99.83 | 115.82 |
| Parse US map | Otter after | 8.437 | 1877 | 99.84 | 115.81 |
| Parse US map | Node | 7.198 | 1897 | 86.75 | 116.00 |
| Parse US map | Bun | 4.989 | 1341 | 41.59 | 54.50 |
| County bounds | Otter before | 33.080 | 9985 | 224.46 | 241.56 |
| County bounds | Otter after | 31.993 | 9546 | 226.32 | 242.99 |
| County bounds | Node | 11.465 | 5975 | 281.89 | 296.44 |
| County bounds | Bun | 11.186 | 3880 | 69.37 | 87.95 |

Parsing took 19.3% less time and the process retired 12.3% fewer instructions.
The candidate was faster in five of six parse pairs. County bounds retired
4.4% fewer instructions, but elapsed time improved in only three of six pairs.
The small median time difference for that workload is inconclusive. The peak
footprint stayed flat for parsing and rose 1.86 MiB for county bounds.

## Paired follow-up

A separate ten-round run alternated the two Otter binaries alone. Each
candidate beat its paired baseline in all ten rounds for both workloads.
Absolute times varied between sessions, so each comparison uses its own
baseline.

| Workload | Median ms/op before → after | Time saved | M instructions before → after | Peak footprint MiB before → after |
|---|---:|---:|---:|---:|
| Parse US map | 6.594 → 5.625 | 14.7% | 2149 → 1876 | 100.01 → 99.97 |
| County bounds | 24.701 → 23.668 | 4.2% | 9955 → 9553 | 222.07 → 225.77 |

Reusing temporary row storage did not yield a measurable reduction in
process peak memory. The full workload used 3.70 MiB more in the follow-up.

## Reproduction

Follow the [real-program preparation instructions](../real-programs/README.md)
with the Vega `us-10m.json` input. For the focused `--json-parse` case use three
warmups, 20 timed parses and final fingerprint `642360:f02747`. For
`geo-counties.warm.cjs` use ten warmups and 24 timed iterations, checking
`154673:8d9ec69a` for every result. Pass `--rounds 6` to `compare.py` for the
same sample count. Its engine ordering differs from the alternating order above.

| Artifact | SHA-256 |
|---|---|
| Before | `54fc4014ecfa99dfb1ef6c90a0b4dd23f913fa735aaa384c88db95bfaf4e9b1d` |
| After | `d9a810009c8273767e1216179b35fcb490b1c5ab4f968c306abe8632bc14a351` |
| Vega input | `1f20340f18e02998937e1b086405ca6a16e6529e50af75d397452b695180164d` |
| Focused script | `0486489e699a7432e0964149d22029b93f4c6b353843a41cd6aeb8ff459a00cf` |
