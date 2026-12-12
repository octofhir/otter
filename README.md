<p align="center"><img src=".github/banner.png" alt="octo/otter — A TypeScript runtime on its own bytecode VM" width="100%"></p>

<p align="center"><b>Embeddable TypeScript/JavaScript runtime and CLI powered by a custom bytecode VM.</b></p>

<p align="center">
  <a href="https://github.com/octofhir/otter/actions/workflows/ci.yml"><img src="https://github.com/octofhir/otter/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://crates.io/crates/otterjs"><img src="https://img.shields.io/crates/v/otterjs.svg" alt="crates.io"></a>
  <a href="https://github.com/octofhir/otter/tree/main/docs/site/src/content/docs"><img src="https://img.shields.io/badge/docs-read-blue.svg" alt="Documentation"></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
</p>

## Overview

Otter is designed to embed scripting in Rust applications or run scripts directly from the CLI:

1. **Embeddable runtime** - Use `otter-runtime` as the active public embedding API
2. **Standalone CLI** - Run scripts with the `otter` binary (`otter-cli` crate)

The runtime is a custom VM with garbage collection, written in Rust. The current core crates are `otter-gc` + `otter-vm` + `otter-runtime`.

## Installation

### As a Rust library

```toml
[dependencies]
otter-runtime = "0.1"
```

### As a CLI

```bash
cargo install otterjs
```

## CLI Usage

```bash
# Create or update a package project
otter init -y
otter add left-pad
otter install
otter outdated

# Run a file, package script, or local package binary
otter app.ts
otter app.mjs
otter app.cjs
otter app.cts
otter app.js input.js --mode fast  # pass all three arguments to app.js
otter dev                       # package.json#scripts.dev
otter run test                  # package.json#scripts.test
otter run eslint                # local node_modules/.bin/eslint

# Check and test through the same module resolver
otter check app.ts
otter test

# Diagnose without changing the package graph
otter --dump-bytecode=json app.ts

# Evaluate inline code
otter -e "console.log('hi')"

# Runtime info
otter info
```

The active developer loop is `init -> install/add/remove -> run/check/test -> diagnose/profile`.
`otter app.js input.js --mode fast` follows Node's argument order. Only
`app.js` runs and `process.argv.slice(2)` is `["input.js", "--mode", "fast"]`.
To evaluate multiple scripts in a shared realm, use the explicit shell form
`otter run base.js program.js driver.js`.

Both forms use the same loader for a single file. Use `.mjs` or
`.mts` for ESM, `.cjs` or `.cts` for CommonJS, or set `type` in
`package.json` for a `.js` entry.
`run` is the single execution command for files, package scripts, and package
binaries; there is no separate `exec` or `build` command in the current surface.
Otter writes `otter.lock`. When `otter.lock` is not present, `otter install`
can import `pnpm-lock.yaml`, `npm-shrinkwrap.json`, or `package-lock.json`,
materialize the recorded packages, and write the native lockfile.

### Permissions

**Run only trusted local programs without permission flags.** `otter app.js`,
`otter run app.ts`, package scripts and installed tools can read and write
files, use the network, read the environment and start processes. This
includes dependencies loaded by the program. Built-in secret-name filters
still apply. Native addons require explicit read and FFI permissions.

`--sandbox` denies host capabilities and disables project module reads.
Any explicit resource flag such as `--allow-read` or `--deny-net` selects
restricted execution. Grant the capabilities the program needs together.
For a restricted file launch, both CommonJS and ES modules can load JS, TS
and JSON dependencies in the project unless explicitly denied. Put permission
flags before the entry. Arguments after it belong to the program.
`otter watch` preserves these permissions across restarts. The Rust embedding API remains
deny-by-default. Inline evaluation, tests and `dlx` receive no automatic
local launch grant.

```bash
otter app.ts                              # trusted local program
otter --sandbox app.ts                    # deny host capabilities
otter --allow-read=./data app.ts          # read files under data
otter --allow-net=api.example.com app.ts  # restrict network access
otter --allow-read --allow-ffi app.ts     # load a trusted native addon
```

## Embedding in Rust

```rust
use otter_runtime::{Runtime, SourceInput};

fn main() -> anyhow::Result<()> {
    let mut rt = Runtime::builder().build()?;
    rt.run_script(
        SourceInput::from_javascript("console.log('hello from otter-runtime')"),
        "main.js",
    )?;
    Ok(())
}
```

## Runtime Features (current)

- Custom bytecode VM + JS/TS compiler with TypeScript support out of the box
- Module/runtime host features live on `otter-runtime`
- Capability-based permissions remain a core design requirement
- Standards-facing Web APIs live in `crates/otter-web`, with host-side slices for `URL`, `Headers`, `Blob`, `Request`, and `Response`
- Otter-specific hosted modules live in `crates/otter-modules`, including importable `otter:kv`, `otter:sql`, and `otter:ffi`
- Core JavaScript builtins (Object/Array/Map/Set/Date/RegExp/JSON/Promise/Proxy/Reflect/Symbol, etc.)
- Test262 runner is active on the current runtime stack

## Status

Otter is actively evolving. Expect regular additions to the runtime surface as more host features land on `otter-runtime`.

## Project Structure

```text
crates/
├── otter-gc           # Active garbage collector
├── otter-vm           # Active VM, compiler, intrinsics
├── otter-runtime      # Active public runtime API
├── otter-modules      # Active otter:* hosted modules (kv/sql/ffi)
├── otter-web          # Active Web API crate
├── otter-test262      # Active conformance runner
└── otter-cli          # CLI binary
```

## Development

```bash
cargo build                              # debug build
cargo build --release -p otter-cli       # release CLI
cargo test --all                         # run tests
cargo run -p otter-cli -- run examples/basic.ts
just quick                              # two moving-GC constructor regressions
just quick gc                           # scavenger and remembered-array regressions
just quick math                         # guarded Math hits and cold-path semantics
just quick native                       # explicit calls, evaluation order, moving roots
just quick properties                   # named slots and shared-cache generated loads
```

The quick checks use incremental debug builds and default to `OTTER_GC_STRESS=1`
when it is unset; explicit stress and Cargo target settings are preserved. On
the measured ARM64 development host, warm command times were 2.18 s for calls,
1.43 s for GC, 1.95 s for Math, 0.83 s for native calls and 1.00 s for properties.
These include Cargo startup; cold compilation can dominate the first run.
The [measurement report](benchmarks/measurements/2026-09-20-gc-jit.md) records
test counts, rebuild costs and the full validation results.
Run `just gate` and required targeted Test262 checks before closing engine changes.

## Benchmarks

Performance tracking uses standard JavaScript benchmark suites instead of local
microbenchmarks:

```bash
just bench              # V8 v7 + Octane smoke selection
just bench-v8           # classic V8 v7
just bench-octane       # full Octane
just bench-ares6        # BrowserBench ARES-6
just bench-web-tooling --only babel
```

See [`benchmarks/README.md`](benchmarks/README.md). Current curated scores live
in [`benchmarks/RESULTS.md`](benchmarks/RESULTS.md).

## License

MIT
