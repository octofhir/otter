# Embedding roadmap

Each row describes a separate check for an Otter embedding workload.
Keep the public host boundary in `otter-runtime` and the existing VM and JIT
execution paths. Measure the same workload before and after each change.

| Order | Work | Acceptance check |
| --- | --- | --- |
| 1 | Reduce restore and teardown costs | Compare direct calls and template scripts at 0 and 1,024 rows on one and four threads. Track p50, p95, teardown and throughput. |
| 2 | Share immutable data | Compare peak RSS for 40 live isolates. Check mutation isolation, donor disposal and full collection. Measure writable page sharing separately from dispatch metadata. |
| 3 | Account for resource use | Test exact limits, rejection before work, and release after failure for restore, compilation, host calls and queued operations. |
| 4 | Suspend interpreter work | Release the worker at a safe boundary. Resume nested calls, exceptions and microtasks with each host effect observed once. |
| 5 | Suspend optimized work | Reconstruct the same continuation from generated code. Compare against the interpreter under moving GC. |
| 6 | Schedule isolates | Show progress for a short task while long computations yield and other tasks wait for I/O. Check cancellation and shutdown. |
| 7 | Control nondeterminism | Run with host time, entropy and ordered completions. Compare observations across repeated executions. |
| 8 | Persist idle snapshots | Restore in a fresh process with validated references, explicit host bindings and bounded decoding. |
| 9 | Persist suspended state | Preserve frames, jobs and spent work. Reject unsupported pending external effects before publication. |
| 10 | Exercise failure paths | Inject allocation failures, check stack bounds and fuzz snapshot decoding. |
| 11 | Minimize embedding builds | Measure binary size, dependency count, build time and empty runtime RSS for actual host configurations. |
| 12 | Combine JS and Wasm accounting | Check shared resource limits and cancellation through nested cross-language calls. |

## Engine safety and collection performance

Keep the current compressed offsets, generated allocation layout and moving
nursery while tightening the Rust ownership rules. Change producers and
consumers together. The Rust example drives the same collector as the CLI
and measures the engine independently of application code.

| Work | Evidence required |
| --- | --- |
| Object creation and full collection | Measure an empty request and three batch sizes. Check every object after collection, then drop the guest reference and record retained bytes. |
| Read-only heap inspection | One page walk classifies fillers, dead and live cells. Forbid unsafe code in the census. Verify that a different Rust type with the same tag cannot inspect or allocate a payload under that registration. |
| Tracing and relocation | Distinguish read-only marking from writable evacuation slots. Bound writable access by the collection phase. Exercise parallel promotion, weak processing and repeated full collections under moving GC. |
| VM tracing boundary | Replace raw slot parameters for weak keys with callback-scoped borrows. Check temporary tagged values and stable fields. A safe tracer must be unable to supply a dangling slot or retain writable access. |
| Root lifetimes | Bind frame registration to the lifetime of its owner. Check nested calls, unwinding and early exits. Compare interpreter and generated frame roots under moving collection. |
| Allocation and reclamation | Measure allocation separately from nursery evacuation and old-space sweep. Compare zero, partial and full survival. Verify accounting and heap integrity after failed promotion. |

### Tracing and relocation

The census, isolate data and weak registries forbid unsafe code. Isolate
names and shape pins report old-space references by value. The marker
receives a copy of each root. The nursery collector borrows the weak
registries in place and lends each writable edge to a single callback.
Frame and ordinary strong payload tracers still supply raw slots at the collector boundary.
The caller must guarantee alignment, lifetime and membership in the heap.

A weak key can become reachable through another table later in the same
pause. Leave unresolved keys intact until an entire pass including its
strong descendants evacuates no new objects. Clear dead keys before
recycling from-space. No callback address survives between passes.

- `cargo test -p otter-gc --test weak_registry_scavenge` checks both table
  orders, removal of the last strong root and an unrooted cycle.
- `cargo test -p otter-vm --lib weakmap_reverse_chain` checks lookup after
  copying and promotion through two VM weak maps.
- `python3 scripts/dev/gc-stress.py target/debug/otter /tmp/weak-check weakmap_reverse_chain --strides 1-16`
  compares the JavaScript result in all three execution modes.

`EphemeronVisitor` borrows both keys and conditional edges from the VM.
A tagged value lends only its compressed offset after image rebasing and
commits the result before returning. Weak processing runs after all
workers join. A compile-fail test checks that the key borrow cannot escape.
The `weak_slots_relocation` corpus exercises weak references, map values,
set membership and finalizer tokens together.

### Frame root ownership

`GcHeap::with_frame_roots` keeps the interpreter and its activation stack
registered for one dispatch callback. Its private guard restores both
registration depths on return and unwind. Each stack owns pending calls
and staged arguments. The interpreter traces its shared cold-frame pool
once per root walk, including records acquired before stack publication.
The VM restores the enclosing JIT context and depth on every exit and
unpins shapes when the outermost turn ends.

- `cargo test -p otter-vm --lib activation_stack::tests` checks a nested
  panic across two nursery collections and a cold record without a stack.
- `nested_callback_roots` exercises JS exceptions and returns through
  builtin callbacks under moving GC.

The dispatch entry still requires stationary owners and valid raw slots.
Host scopes publish the interpreter once through a borrowed owner callback.
Temporary builder values live in the interpreter's root walk.

### Dense root storage and native objects

The GC root arena owns a dense vector of live records. A side table maps
stable indices to their current positions. Removing a record updates the
moved record's back link, invalidates the key and recycles its slot unless
its generation is exhausted. A key carries an issuing arena identity even
for nested builders. This arena forbids unsafe Rust. It stores the roots
of moving objects, so the nursery still relocates their payloads.

Native locals carry a 32-bit owner and 32-bit slot. The interpreter checks
ownership before addressing a slot. Layout construction uses the same
object allocator as bytecode. Its initializer and the collector borrow
the same cells for both inline and overflow values. Cloning a heap image
shares immutable buffers and hook lists. Restores own their writable pages.

The heap owns the VM root set, including native frame anchors, installed
code roots and pending compilation jobs. Collection follows these roots
without borrowing the interpreter. Calls publish small operand packets
in reusable heap slots. Larger packets share an owned buffer with the
collector. Both scopes remove the registration on return or unwind.
Detached activations publish their input queue directly.

Temporary VM roots live in typed handle scopes, not in registered Rust
stack slots. Reload a local after every allocating or reentrant operation.
Queued calls report copies of strong edges to the marker. Only nursery
evacuation borrows their storage mutably, and it forwards one edge at a
time. Native frame chains and other runtime sources still use slot visitors.
Native contributors should use `NativeCtx::scope` and its typed builders.

Measure warm schema lookups with
`cargo run --release -p otter-vm --example layout_lookup`. The cache checks
the root, tag and ordered keys on every hash match. This measurement
excludes object creation. Measure local root publication separately with
`cargo bench -p otter-gc --bench bench_handle_scope_overhead`.

### Reproduce the collection measurements

```sh
python3 scripts/dev/gc_unsafe_audit.py
cargo run --release -p otter-runtime --example object_gc > object_gc.csv
```

The audit counts rustc diagnostics by kind and source file for the host library
with default features. It excludes test-only code. Compare the same toolchain,
target and features. Review the invariants behind each operation separately.

The example uses two kept functions in one direct runtime. Each size has two
warm-up rounds and eleven reported rounds. Creation includes the Rust call,
array and three-field literals. The minor and major columns count automatic
cycles during that call. The next two timings cover explicit `Runtime::force_gc()?`
calls with the array retained and after clearing it. Verification runs between
those calls, outside the timed regions. Each explicit call must advance the
full collection count once. Live bytes describe GC cells after reconciliation.
Measure process RSS separately to account for native memory and page residency.

Build each revision in a separate target directory. Copy the executables to
equal-length paths and use the same working directory. The executable path
can change the live-byte control. See the [object and collection results](../../benchmarks/measurements/2026-12-23-object-gc.md).
Alternate fresh processes
and compare per-process medians with repeat runs of the same binary. Keep the
zero-object control visible because it includes call and array costs. Use
allocation counts and live bytes to investigate timing changes before
changing collector policy.

## Current scope

All twelve rows have checks for the workloads described below. Rows 5
and 9 distinguish pausing locally from transferring between workers. A cooperative loop poll
with a safepoint returns the optimizing body to the interpreter
before yielding. This applies to both optimized function entry and OSR.
The VM reconstructs the register window and preserves OSR eligibility.
The host can stop or resume at that point. Outer activations still need
the original guarded stack until they return.

The `warmed_function_reconstructs_before_pause_without_replaying_caller`
regression warms a nested call before enabling the host gate. It checks
resume and cancellation, preserved object identity, exact effect counts,
unchanged optimizing deopt counters and stack reservation release.
It passed alongside the two OSR pause regressions at GC strides 1–16
on macOS arm64.

An optimized poll inside a spliced loop restores its callers and stages
the descendant calls in order before the host decision. The
`inline_loop_pause_restores_caller_and_callee_before_host_decision` test
earns a production inline, checks every surrounding effect on resume,
and verifies cancellation discards the pending calls. Both paths keep
optimizing deopt counters unchanged. After resume the task reaches a
delegated yield and transfers to an interpreter-only worker without
the loop functions. The test compares both results with an uninterrupted
interpreter, verifies cumulative work and runs under GC strides 1–16
on macOS arm64. The transfer happens at the yield. The earlier host pause
inside optimized code remains thread-local.

Synchronous generators can move at `yield` and between authorized
generators at `yield*`. The `delegated_stack_moves_to_another_worker`
test transfers three nested generators across threads, exercises abrupt
resumes and moves the surviving outer frame back at a subsequent yield.
The `hot_generator_crosses_process_without_replaying_the_loop` regression
runs a hot helper on the donor, then resumes the generator in a separate
interpreter-only process that has no such helper. The receiver supplies
the matching generator function. Custom delegate methods and async generators
remain outside this transfer path.

The `mixed_jobs_and_generator_share_state_across_two_handoffs` regression
transfers a queued callback, a Promise chain, a waiting async function
and a generator together. It advances one job before the second handoff.
Both functions share a counter and the handler receives the same iterator
as the selected global. Both hosts authorize each role independently.

The `optimized_work_moves_between_workers_at_successive_awaits` regression
uses three isolates across two threads. The first runs a hot loop, reaches
an await and releases its stack. The second restores the named async frame,
runs one job with cooperative pauses and checkpoints the next await.
The final isolate completes the invocation. Only owned bytes cross the
worker boundary. Both transfers preserve cumulative charges. An arbitrary
paused native call chain still cannot move to another worker.

The three-isolate test in `work_slices` runs on one executor thread.
A short command finishes while a peer waits for I/O and another computes
in slices. The stack regression uses a limit of 32 including the script.
All three policies must execute 31 recursive bodies, unwind 31 finally
handlers, catch RangeError and run a subsequent microtask. Generated
entries check logical depth before publication. The caller projects an
entry refusal at its own call site, so final engine failures stay terminal.
A separate hot loop keeps an object live while replacing its original
property. It checks identity, mutations and finally counts against the
interpreter after repeated pauses. Both regressions passed with
`OTTER_GC_STRESS` set to each stride from 1 through 16 on macOS arm64.

The checkpoint decoder tests exercise 4,096 seeded mutations and a cyclic
graph at the value and subscription limits on a 256 KiB thread stack.
The async checkpoint test checks spent work across a process boundary.
The ordered native completion test varies completion timing across three
runs while holding guest clock and random inputs fixed. The Wasm tests
cross from JavaScript through Wasm to a JavaScript callback, exercise
interruption and cumulative work exhaustion, then reuse the store.

Restore uses private GC counters and
shared dispatch metadata. The account independently limits concurrent restore bytes and UTF-8
compiler inputs. `compilation_budget` covers admission, cache hits, retries,
dynamic imports and concurrent host preparation. `completion_admission`
checks host-operation and queue reservations through dispatch and failure.
The shared shape index reduced peak RSS by 0.7–0.8 MiB for 40 live
isolates on an M1. In a 25-round single-thread comparison with direct calls,
median restore time rose from 72.62 to 73.25 µs for an empty table and
from 87.33 to 88.54 µs for 1,024 rows. Track this cost alongside memory
when evaluating further sharing.
Page relocation still updates private objects.

A managed script now reuses one request channel and one reply channel
for all its yields. The VM closes the active slice before waiting and
starts a new one only after admission. The `work_slices` integration test
checks the ordered console effects of nested throws, catch, finally and
a queued microtask under all three tier policies. The direct async API
`Box<Runtime>::run_script_with_yields` keeps the complete call chain on a
guarded stack, returning the thread to the local executor at each pause.
Two direct isolates can interleave on one thread. The dedicated handle
path still parks its own thread. Portable handoff requires a supported JS suspension point.

Guest clock and Math.random controls work on direct and managed runtimes.
In-process templates capture the current stream position. Managed isolates
can deliver pending async native settlements in admission order. Timer
and worker ordering remain independent. The `runtime_context` tests restore
selected global data in a fresh process under a new host configuration.
The bounded decoder validates names, descriptors and graph references before
installation. Cumulative work survives repeated data restores under the
receiving host's budget. Templates and global snapshots refuse parked
atomic waits and outstanding imports. The `microtask_checkpoint` tests transfer a
pending FIFO of named calls and ready Promise handlers across processes.
They verify target-side rebinding, argument and result aliases, settlement
and recovery of the unexecuted tail after a throw. Pending native Promise
chains rooted at ready named reactions retain ordered branches and both
settlement paths. The decoder walks the subscriptions iteratively with a
shared limit of 4,096 jobs and subscriptions. Ready frames of named
async functions carry local values and a result Promise into a matching
receiver template. Tests cover cross-process transfer and successive
checkpoints at different awaits in the same invocation without replay.
Pending awaits on native results of captured jobs preserve subscription
order and resume on either settlement path. Loops and nested handlers
retain live locals and pending returns or throws across `finally`. A
checkpoint can move the same invocation after successive visits to one
await. The liveness pass revisits a loop when its header gains a live register.
Named async closures transfer chains of up to 32 lexical environments.
Shared parents are serialized once across ready and pending frames.
Restoration checks binding names, kinds and sharing at each depth before
writing any slot. Scopes containing unrelated slots remain unsupported.
Tests mutate and truncate pending subscriptions and reject altered handler
layouts. Whole-realm persistence,
waits on external producers, general suspension points and
native stack migration remain open.

Failure tests step through the reported byte shortfalls for compilation,
retained modules and checkpoint restore. They retry the same lazy function
or snapshot and check that the function executes once. A separate heap-cap
test forces failure while installing captured data after a resume is queued.
It verifies that all account balances return to baseline, the template
stays clean and a larger heap restores the original bytes.

The executable startup image decoder checks minimum record widths,
page ordering, span overlap and cage bounds. Dormant function headers,
forwarding tables and atom IDs retain a shared source/module charge until
the last dormant owner releases them. This decoder still trusts the same
executable's native pointers and heap layouts. External checkpoint files
need independent validation and explicit bindings before any restoration.

Use [Runtime principles](../site/src/content/docs/engine/runtime-principles.md)
for the current host contract and [Jillclimb](https://github.com/openai/jillclimb)
for the reference execution model.

WebAssembly starts and exports now consume the calling isolate's work
budget. The Web API integration tests cover termination of a long Wasm
loop by host interruption, rejection across repeated imports, and start
function exhaustion. Synchronous Wasm still occupies the worker until a
return or trap. WebAssembly linear memory shares the isolate's ExternalBytes limit.
Tests cover imported memory, failed multi-memory admission, growth from
both languages, start traps and release across two isolates. Table storage uses the same account with one pointer width per slot.
Wasm validation and compilation borrow the input range under CompilationBytes.
Wasm and translated asm.js charge each loaded image once against
GeneratedCodeBytes before publication. Tests cover exact admission,
repeated instances, import failure, start traps, GC and store teardown.
Wasmtime compiler scratch space still falls outside the ledger.

## Restore, first request and teardown

On macOS arm64 with default HTTP support, build the embedding benchmark
with `CARGO_PROFILE_RELEASE_FAST_DEBUG=0 cargo build --locked --profile release-fast -p otter-runtime --bench embedding`.
Run `python3 benchmarks/embedding.py <binary> --direct --rounds 5 --runs 200 --rows 0 1024 --threads 1 4`.
These are medians across five rounds of 200 requests per thread. Times
are in microseconds. Response includes restore. Throughput includes
teardown. Both modes build a fresh isolate from the same template per
request. Direct invokes the named function. Script evaluates `lookup()`.

| Mode | Rows | Threads | Restore p50 | Response p50 | Response p95 | Teardown p50 | Requests/s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| direct | 0 | 1 | 78.58 | 81.88 | 84.58 | 7.67 | 11002 |
| script | 0 | 1 | 79.08 | 89.88 | 95.92 | 8.62 | 9937 |
| direct | 0 | 4 | 95.42 | 100.96 | 332.58 | 12.67 | 20938 |
| script | 0 | 4 | 96.83 | 117.50 | 374.62 | 16.21 | 18019 |
| direct | 1024 | 1 | 93.67 | 105.42 | 120.79 | 10.88 | 8263 |
| script | 1024 | 1 | 93.71 | 113.21 | 120.83 | 11.75 | 7816 |
| direct | 1024 | 4 | 110.29 | 125.62 | 398.42 | 16.62 | 17793 |
| script | 1024 | 4 | 111.67 | 141.08 | 472.54 | 20.29 | 15458 |

For 1,024 rows and four threads, direct dispatch handled 15.1% more
requests per second than script evaluation. At one thread their p95
responses were within 0.1 µs. These numbers compare two ways to call
the same build. They do not measure the cost of the depth guard.

For writable data, run the same harness with
`--resident 40 --rows 262144 --rounds 3`. Each new isolate verifies
the initial array value before editing. Peak RSS covers the process
with the entire cohort alive. The measurements include other runtime
allocations and cannot isolate the cost of an individual copied page.

| Writes per isolate | Median peak RSS (MiB) | Median batch (ms) |
| --- | ---: | ---: |
| None | 49.27 | 6.61 |
| Every 16,384th element | 58.86 | 7.93 |
| All elements | 129.38 | 47.05 |

## Heap capture and explicit collection

On macOS the in-process image uses Mach private copies for aligned prefixes
of large, multi-page regions on capture and restore. Unaligned buffers,
tails and failed Mach copies use ordinary byte copies. Heap limits still
charge the entire logical allocation. A later write can incur a page fault.

Run `cargo test --locked -p otter-gc --lib measure_private_pages -- --ignored --nocapture`
on macOS with a page-aligned allocator. On Apple silicon the median of 31
captures of one 8 MiB zero-filled reference vector in the test profile fell
from 561.5 µs to 14.25 µs. This excludes disposal. After donor mutation,
donor disposal and restore, Mach reported the copied flag on 1 of 512
16 KiB pages. A rooted full collection left the count at 1. A write in the
middle raised it to 2. This measures a mapping flag, not process RSS.
Populated references may require relocation writes on many more pages.

Run `python3 benchmarks/gc_compare.py /path/to/quickjs-oxide` using a trusted
checkout of [QuickJS-Oxide at d0bd0da](https://github.com/pocket-nexus/quickjs-oxide/tree/d0bd0da8af07c2dc9c6bb115c8a27ae335add65a).
The runner builds two isolated release projects with Otter default features
disabled and QuickJS-Oxide defaults enabled. Each process warms up three
times per condition and measures 21 batches of 30,000 self-referential
objects. Each batch drops or retains the array before two timed explicit
collections with no intervening JS. The second call can still promote
survivors. Validation, resetting the root and a final cleanup collection
are outside all timers.
Evaluation includes the host call, result formatting and any automatic GC.
Otter requests memory release during explicit GC. The engines may do
different amounts of work before and during that call.

macOS arm64, milliseconds, median of three process-level percentiles.
Each cell reports p50 / p95. The runner alternates process order.

| Engine | Retained | Evaluation | Explicit GC | Repeat GC |
| --- | ---: | ---: | ---: | ---: |
| Otter | 0 | 3.379 / 5.199 | 0.429 / 0.816 | 0.235 / 0.361 |
| QuickJS-Oxide | 0 | 4.736 / 4.910 | 0.224 / 0.237 | 0.020 / 0.023 |
| Otter | 30,000 | 3.359 / 3.543 | 2.041 / 2.329 | 1.149 / 1.364 |
| QuickJS-Oxide | 30,000 | 4.738 / 4.956 | 0.386 / 0.398 | 0.384 / 0.395 |

[QuickJS-Oxide's collector](https://github.com/pocket-nexus/quickjs-oxide/blob/d0bd0da8af07c2dc9c6bb115c8a27ae335add65a/core/src/heap/gc.rs)
marks non-moving records with per-arena side bitmaps and eagerly sweeps
the arenas. Otter normally scavenges young objects before marking old
space. Keep the generational design for now. Profile survivor copying,
marking and sweeping independently before changing it. Side bitmaps could
reduce writes to shared object headers. Test this on populated snapshot
pages separately from relocation writes. These timings cannot attribute
the difference to mark storage or predict automatic pause distributions.

## Executable size by profile

The CLI explicitly enables `otter-runtime/startup-image`. Embedders that
patch a startup image into their own executable must also enable this
feature. Other builds omit the reserved section. In-memory templates and
portable checkpoints do not use this section.

The following measurements use the same direct `empty_runtime` example
without HTTP on macOS arm64. Dev builds used `CARGO_PROFILE_DEV_DEBUG=0`.
The startup-image column indicates an empty reservation in the executable.
The last column measures a separate copy produced by the system `strip`.
Mach-O alignment and signing can change the size slightly on each rewrite.

| Profile | Startup image | File bytes | Stripped copy bytes |
| --- | --- | ---: | ---: |
| dev | enabled | 113456096 | 75119056 |
| dev | disabled | 105022864 | 66682248 |
| release | enabled | 36957168 | 32967304 |
| compact | enabled | 32060640 | 32060664 |
| compact | disabled | 23569488 | 23569528 |

The compact local host without an image reservation reached a median peak
RSS of 8,601,600 bytes across five launches. Both compact builds already
strip symbols during linking.

With the reservation enabled, `size -m` reports 8,388,640 bytes in
`__otter_image`, including its header and alignment. In the dev build
`__text` accounts for 31,541,288 bytes and `__LINKEDIT` for 53,051,392
bytes. Stripping removes only part of the latter. In release the machine
code occupies 13,731,240 bytes. The two constant sections together take
8,409,840 bytes. These are executable sizes, independent of the heap limit.

A separate release run with the default HTTP feature and no startup-image
reservation measured 33,197,056 bytes, or 28,215,152 bytes after stripping.
This configuration differs in both features from the release row above.

Reproduce the local host measurements with
`python3 benchmarks/embedding_footprint.py --profile compact --host runtime-local --stripped-size`.
To measure a reserved build use
`cargo build --locked -p otter-runtime --example empty_runtime --no-default-features --features startup-image --profile compact`.
The workspace `compact` profile optimizes for size. Runtime performance
requires a separate workload comparison.

## Empty host footprint

Run `python3 benchmarks/embedding_footprint.py --cold` on macOS or Linux
for independent release targets. The harness reports Cargo wall time,
unique normal and build dependency packages excluding the root, executable
bytes and the median process peak RSS over five fresh launches. The examples
build one runtime and drop it without running a script. Peak RSS includes
bootstrap and teardown. The Web example does not initialize a Wasm engine.

To compare only direct hosts, run
`python3 benchmarks/embedding_footprint.py --profile dev --host runtime-local --host runtime`.
The local host disables the runtime's default HTTP feature. Hosts can
still supply a module provider. The Web crate explicitly enables HTTP.

Before the startup-image reservation became optional, Cargo dev builds
on macOS arm64 with Rust 1.100.0-beta.7 and
`CARGO_PROFILE_DEV_DEBUG=0` produced the following paired measurements.
Each row uses the same `empty_runtime` source and five fresh launches.

| Host | Dependencies | Binary bytes | Median peak RSS bytes |
| --- | ---: | ---: | ---: |
| Runtime without HTTP | 218 | 113477504 | 19398656 |
| Runtime with HTTP | 257 | 124566960 | 19955712 |

The local build omitted 39 dependency packages and reduced binary size by
8.9%. The median peak RSS difference was about 0.53 MiB. These measurements
cover an empty host and say nothing about script throughput.
Separate clean target builds took 102.1 s without HTTP and 87.9 s with HTTP
in one run. Other Cargo jobs overlapped the first build, so these timings
do not establish a compilation speedup or regression.

An earlier run on macOS arm64 with `--profile dev` and cached dependencies produced these
measurements. Build times with shared caches are unsuitable for comparisons.

| Host | Dependencies | Binary bytes | Median peak RSS bytes |
| --- | ---: | ---: | ---: |
| Runtime | 257 | 144764624 | 20561920 |
| Web with Wasmtime text parsing | 325 | 208256152 | 36749312 |
| Web with binary-only compilation | 323 | 202869976 | 36749312 |

The Web API accepts binary modules. WAT parsing remains a test dependency
for fixture generation. These development measurements do not establish a
release size or throughput improvement.
