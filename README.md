<p align="center"><img src=".github/banner.png" alt="octo/otter — A TypeScript runtime on its own bytecode VM" width="100%"></p>

<p align="center"><b>Embeddable TypeScript/JavaScript runtime and CLI powered by a custom bytecode VM.</b></p>

<p align="center">
  <a href="https://github.com/octofhir/otter/actions/workflows/ci.yml"><img src="https://github.com/octofhir/otter/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/octofhir/otter/tree/main/docs/site/src/content/docs"><img src="https://img.shields.io/badge/docs-read-blue.svg" alt="Documentation"></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
</p>

Otter runs JavaScript and TypeScript on a Rust bytecode interpreter with
baseline and optimizing JIT compilers. You can run a program with the CLI,
call a JavaScript function from Rust, or expose your own Rust types to scripts.
The project is pre-release. Build the CLI and runtime from the same checkout.

## Run your first script

Install Rust through rustup so Cargo picks up the [pinned toolchain](rust-toolchain.toml).
From the repository root, build the CLI and run the [TypeScript example](examples/basic.ts).

```sh
cargo build --locked -p otter-cli --bin otter
./target/debug/otter --sandbox examples/basic.ts
./target/debug/otter -p '6 * 7'
```

The first command that runs Otter prints a greeting and a few TypeScript
examples. The second prints `42`. For an optimized binary on your PATH,
run `cargo install --locked --path crates/otter-cli --bin otter`.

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
deny-by-default. Inline evaluation, tests and `otter x` receive no automatic
local launch grant.

```bash
otter app.ts                              # trusted local program
otter --sandbox app.ts                    # deny host capabilities
otter --allow-read=./data app.ts          # read files under data
otter --allow-net=api.example.com app.ts  # restrict network access
otter --allow-read --allow-ffi app.ts     # load a trusted native addon
```

## CLI usage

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
otter run --script test         # package.json#scripts.test
otter run --bin eslint          # local node_modules/.bin/eslint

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

Use `--interpreter` for bytecode execution alone or `--jitless` to keep the
template baseline compiler and disable optimization. For a trace of tier
changes and deoptimizations, see the [JIT debugging guide](docs/site/src/content/docs/engine/jit-debugging.md).

## Call JavaScript from Rust

For an application next to this checkout, add a path dependency to `Cargo.toml`.

```toml
[dependencies]
otter-runtime = { path = "../otter/crates/otter-runtime" }
```

Load the script once and reuse the function handle in the runtime that created it.

```rust
use otter_runtime::embedding::{CallArgument, OtterError, Runtime, SourceInput};

fn main() -> Result<(), OtterError> {
    let mut runtime = Runtime::builder().build()?;
    let source = SourceInput::from_javascript("function double(n) { return n * 2 }");
    runtime.run_script(source, "math.js")?;
    let double = runtime.global_function("double")?;
    let answer = runtime.call(double, &[CallArgument::Number(21.0)])?;
    assert_eq!(answer.completion_string(), "42");
    Ok(())
}
```

The [embedding API](crates/otter-runtime/src/embedding.rs) also provides
runtime handles, permissions, resource limits and snapshots. For a runnable
example with explicit collections, see [object_gc.rs](crates/otter-runtime/examples/object_gc.rs).

## Write an extension

Start with the [extension template](examples/extension-template/src/lib.rs).
It registers a class, a global namespace and an importable module. Its
[macros](crates/otter-macros/README.md) marshal Rust values and manage roots.
If you build a JavaScript object directly, use a
[handle scope](docs/site/src/content/docs/extensions/handle-scopes.md)
to keep its fields valid across allocations.

```sh
cargo test -p otter-extension-template
```

## Find your way around

| Area | Code |
| --- | --- |
| Parsing, compilation and bytecode | [syntax](crates/otter-syntax), [compiler](crates/otter-compiler), [bytecode](crates/otter-bytecode) |
| Execution and memory | [VM](crates/otter-vm), [JIT](crates/otter-jit), [GC](crates/otter-gc) |
| Host integration | [runtime](crates/otter-runtime), [Web APIs](crates/otter-web), [Node.js](crates/otter-node), [hosted modules](crates/otter-modules) |
| Tooling | [CLI](crates/otter-cli), [package manager](crates/otter-pm), [TypeScript declarations](packages/otter-types/README.md) |

## Development

```sh
just quick gc                          # focused moving-GC regressions
just quick all                         # calls, GC, math, native and property tests
cargo test -p otter-runtime            # runtime tests
just gate                              # engine validation
```

The quick checks use incremental debug builds and default to `OTTER_GC_STRESS=1`.
Use `just --list` to explore other recipes. To run a focused ECMAScript check,
initialize the [Test262](crates/otter-test262/README.md) submodule first.

```sh
git submodule update --init vendor/test262
just test262-dir built-ins/Math
```

The [ECMAScript](ES_CONFORMANCE.md) and [Node.js](NODE_CONFORMANCE.md)
reports describe dated runs. Check the recorded revision or date before
using a result to interpret today's behavior.

## Benchmarks

```bash
just bench              # V8 v7 + Octane smoke selection
just bench-v8           # classic V8 v7
just bench-octane       # full Octane
just bench-ares6        # BrowserBench ARES-6
just bench-web-tooling --only babel
```

See the [benchmark guide](benchmarks/README.md) for workload selection,
measurement rules and reproducible captures.

## License

[MIT](LICENSE)
