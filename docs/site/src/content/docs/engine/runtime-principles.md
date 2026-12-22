---
title: "Runtime Principles"
---

Otter's runtime must be designed as a predictable tenant inside a Rust
application. Raw throughput matters, but a script that monopolizes CPU,
heap, off-heap memory, host operations, or the event loop is a runtime
bug even when it is executing valid JavaScript.

The target is a CLI-oriented and embeddable JS/TS engine that can be used
in high-load services without forcing the host application to trust user
code to be polite.

## Build a host without the bundled HTTP client

For a host that runs local scripts or supplies its own module transport,
disable the default features of the runtime dependency.

```toml
[dependencies]
otter-runtime = { path = "crates/otter-runtime", default-features = false }
```

The default `http` feature provides the built-in remote module transport
and `web_fetch_host`. Without it, an authorized remote dependency requires
an explicit `remote_module_provider` on the builder. Local modules and
in-memory source entries still work. Capability checks apply to custom
providers too. Cargo combines features across dependencies. Adding
`otter-web` enables `http` for its Fetch implementation.

## Reserve space for an executable startup image

Enable the `startup-image` feature of `otter-runtime` when the host writes
a bootstrap image into its own executable after linking. The Otter CLI
enables it explicitly. This reserves 8 MiB plus the section header even
when the section is empty. Without it the runtime bootstraps normally
and writing an image into that executable fails. In-memory templates
and portable data checkpoints work in both configurations.

## Package a smaller executable

Build the direct host example from the workspace root with
`cargo build -p otter-runtime --example empty_runtime --no-default-features --profile compact`.
The `compact` profile uses ThinLTO, a single codegen unit, size optimization,
unwinding and symbol stripping. The `http` feature is independent of this
profile. Retain a symbolized build for debugging and measure execution
speed on the host workload before choosing a deployment profile.

For an application in a different workspace, set the profile at that
workspace's root. Cargo uses the final application's profile settings.

```toml
[profile.compact]
inherits = "release"
opt-level = "s"
lto = "thin"
codegen-units = 1
panic = "unwind"
debug = 0
strip = "symbols"
```

## Access the default realm from Rust

```rust
use otter_runtime::embedding::{Runtime, RuntimeGlobalValue, OtterError};

fn inspect() -> Result<(), OtterError> {
    let runtime = Runtime::new();
    let context = runtime.context();
    let global = context.global_object()?;
    assert_eq!(global.get("undefined")?, Some(RuntimeGlobalValue::Undefined));
    assert_eq!(global.get("missing")?, None);
    Ok(())
}
```

Use `Runtime::builder().build()?` to propagate initialization errors.
`Runtime::new()` panics if default initialization fails. The borrowed view
reads own properties by literal key. `has` includes accessors. `get` returns
owned primitives and rejects getters, objects, symbols, BigInts and invalid
UTF-16. It never evaluates JavaScript. Use a mutable runtime to write.

```rust
let mut runtime = Runtime::builder().build()?;
runtime.define_global("tenant", "demo")?;
let names = &["tenant"];
let bytes = runtime.context().global_object()?.snapshot(names)?;
let restored = Runtime::builder().build_from_globals(names, &bytes)?;
assert_eq!(restored.context().global_object()?.get("tenant")?,
           Some(RuntimeGlobalValue::String("demo".into())));
```

Choose the names on the receiving host in the same order. Existing own
bindings and global lexical collisions fail restoration. The host supplies
permissions and code independently. Keep host operations idle before export.
Both global data snapshots and reusable templates reject pending microtasks,
timer callbacks, dynamic imports and poll-driven atomic waits. Rejection leaves
the direct runtime's waiters intact. The host can notify them, call
`drive_pending_atomic_waits` and retry.

Global data snapshots carry cumulative work units across processes. The
receiving host chooses the policy. With Reject or Yield, a saved total above
the limit fails before runtime construction. At the exact limit, restoration
succeeds and the next charge crosses the limit. Observe keeps counting.
Restoring starts with zero current-slice work. Historical timers, peaks and
call counts remain local to the donor. Reusable templates still give each new
request its own budget.

Keep snapshots in trusted storage when using the counter for quotas.
Structural validation cannot detect edits to a plausible counter or prevent
reuse of an older snapshot. The host must control which image may resume.

Snapshots preserve shared references, cycles, array holes and data attributes
for supported plain records and ordinary arrays. They exclude functions,
accessors, symbol keys, custom prototypes, execution frames and jobs.
This internal format has no cross-release compatibility guarantee.
Limits are 8 MiB, 65,536 total values including holes, 1–256 roots and
256 keys per record. The target charges input bytes to
`SnapshotRestoreBytes` during validation and installation.

## Transfer named microtasks between processes

Use `run_script_deferred` when the host owns the next checkpoint. It runs
the script, discards its completion value and leaves queued jobs for
`run_microtasks`. An ordinary `run_script` performs its own checkpoint.

```rust
use otter_runtime::embedding::{Runtime, SourceInput, OtterError};

fn transfer() -> Result<(), OtterError> {
    let mut donor = Runtime::new();
    donor.run_script_deferred(SourceInput::from_javascript(
        "globalThis.n = 1; function inc(){ n++ } queueMicrotask(inc);"
    ), "donor.js")?;
    let data = &["n"];
    let callbacks = &["inc"];
    let bytes = donor.context().global_object()?
        .snapshot_with_microtasks(data, callbacks)?;

    // The receiving process provides its own trusted implementation.
    let template = Runtime::builder().build_template(
        SourceInput::from_javascript("function inc(){ n++ }"), "handlers.js"
    )?;
    let mut target = template.build_from_checkpoint(data, callbacks, &[], &bytes)?;
    drop(donor);
    target.run_microtasks()?;
    Ok(())
}
```

The donor keeps its queue, even on capture failure. Choose one owner to
continue. A successful restore queues the named functions in FIFO order and
does no callback work until the host drives the checkpoint. Drain before
starting another script. If a callback threw, the remaining queue includes
the unexecuted tail followed by jobs created during the failed drain.

Both hosts select callback names independently. Each must refer to a callable
own data property. The donor rejects ambiguous aliases. The receiver authorizes
up to 4,096 ready jobs and downstream subscriptions combined, including
repeated uses of a handler. Each pair of fulfillment and rejection handlers
counts as one subscription.
Protect checkpoint integrity and prevent duplicate delivery where effects matter.

The receiving template authorizes ordinary calls and Promise handlers
separately. For example, after deferring a script containing
`globalThis.out = Promise.resolve(payload).then(transform).catch(recover)`, capture and
restore the queued handler with the following calls.

```rust
let data = &["payload", "out"];
let handlers = &["transform", "recover"];
let bytes = donor.context().global_object()?
    .snapshot_with_microtasks(data, handlers)?;
let mut target = template.build_from_checkpoint(data, &[], handlers, &bytes)?;
target.run_microtasks()?;
```

The receiving template must define both handlers. Only `transform` is ready.
If it throws, the VM queues `recover` with the rejection reason. Branches
on the same Promise retain registration order. Missing handlers propagate
the original value or rejection. A handler argument can share references
with restored globals. Each native result retains its identity across aliases.

Export requires a queued named reaction at the start of each chain. Every
downstream result must be a pending native Promise without own properties
or a custom prototype. Both hosts must list every named handler, even on
branches that might never run. A ready reaction uses two value slots and
each downstream subscription uses one. An ordinary call still takes zero
arguments. Both job types require the default realm, an undefined receiver
and empty async context. Code and captured closures stay local.

Suspended frames, anonymous handlers, custom Promise capabilities, outstanding
imports, timers, atomic waits, pending rejection notifications and finalizer
scans prevent capture. Use
`run_microtasks` to service a local checkpoint, including pending rejection
notifications when the FIFO itself is empty.

### Stop between queued jobs

After `run_script_deferred` or a restore, `runtime.run_one_microtask()?`
consumes at most one FIFO record. It returns false if the queue is empty
or another drain is active. A job can enqueue more work. Those jobs follow
the previous tail, including when the current job throws. The VM keeps the
tail traced in place. A budget refusal before dispatch leaves the first
record queued.

To share a local executor during a long job, use the same yielding budget
and decision callback as for `run_script_with_yields`.

```rust
use otter_runtime::embedding::{
    Runtime, SourceInput, WorkBudget, WorkBudgetExceededAction, WorkSliceDecision,
};

let runtime = Box::new(Runtime::builder().work_budget(WorkBudget {
    on_exceeded: WorkBudgetExceededAction::Yield,
    max_work_units_per_turn: Some(1024),
    ..WorkBudget::default()
}).build()?);
let resume = |_| async { WorkSliceDecision::Resume };
let source = SourceInput::from_javascript(
    "async function work(){const a = await 20; const b = await 22; answer = a+b}
     globalThis.answer = 0; globalThis.out = work();"
);
let (runtime, result) = runtime
    .run_script_deferred_with_yields(source, "job.js", resume).await;
result?;
let (runtime, stepped) = runtime.run_one_microtask_with_yields(resume).await;
assert!(stepped?);
// The second await is now ready. The first will never be repeated on restore.
let bytes = runtime.context().global_object()?
    .snapshot_with_async_frames(&["answer", "out"], &[], &["work"])?;
```

The final full checkpoint handles remaining jobs, rejection notifications,
finalization and dynamic imports. An empty FIFO alone does not establish
that all checkpoint effects have run. When transferring a checkpoint,
finish the drain on the receiving runtime and retire the donor to avoid
duplicate effects.

## Resume an async function in another process

Opt in separately on both hosts. The ordinary microtask snapshot rejects
suspended frames. A ready resume means that the awaited value has settled
and the VM has already queued the continuation.

A pending await can also travel when its native Promise is produced by
a captured job or one of its downstream subscriptions. For example, given
`p = Promise.resolve(40).then(produce)` and `out = work(p)`, list
`produce` as a Promise handler and `work` as an async frame. The receiver
attaches the frame to `p` in the original subscription order. Only settlement
queues the resume. An uncaught rejection propagates to `out` and its rejection handlers.
The frame counts as one subscription against the shared 4,096 limit.
A selected Promise awaiting a separate host resolver has no portable producer
and prevents capture. Include the result Promise in the selected globals
to require that its producer is present.

```rust
use otter_runtime::embedding::{Runtime, SourceInput, OtterError};

fn transfer_await() -> Result<(), OtterError> {
    const BODY: &str = "async function work(x){starts++; const saved=x+1; const y=await x; return saved+y;}";
    let mut donor = Runtime::new();
    donor.run_script_deferred(SourceInput::from_javascript(format!(
        "{BODY} globalThis.starts=0; globalThis.out=work(20);"
    )), "sender.js")?;

    let names = &["starts", "out"];
    let frames = &["work"];
    let bytes = donor.context().global_object()?
        .snapshot_with_async_frames(names, &[], frames)?;
    let template = Runtime::builder().build_template(
        SourceInput::from_javascript(BODY), "receiver.js"
    )?;
    let mut target = template.build_from_async_checkpoint(
        names, &[], &[], frames, &bytes
    )?;
    drop(donor);
    target.run_microtasks()?;
    Ok(())
}
```

The prefix increments `starts` once. The receiver restores the local
`saved` and completes `out` with 41. The two lists before `frames` authorize
ordinary callbacks and Promise handlers. A rejected await enters the innermost applicable
handler or rejects the restored result Promise. Named downstream subscriptions still apply.

**Treat these bytes as sensitive and trusted.** They include the function's
source text, arguments, register values and captured bindings. Protect confidentiality, integrity
and freshness. Restoring a frame skips all checks in the prefix. The receiver
compares the source and register layout to its own function and derives the
resume location from its own verified code. It never compiles snapshot text.

A named async function may contain multiple awaits. Each
portable frame records the zero-based ordinal of its own await. The receiver
rejects a missing site and derives the destination register locally. Authorizing
a function permits entry after **any** of its supported awaits. An ordinal
changed to another valid site cannot be detected by the layout check.

Branches, loops and nested `try/catch/finally` blocks can cross a checkpoint.
Revisiting the same await uses the saved loop state. Registers used only
by a later iteration survive even if the current await is already settled.
The receiver checks the ordered handler ranges, targets and exception
registers against its own code. A checkpoint inside `finally` retains the
pending return value or exception. While settlement is unknown, capture
keeps registers needed by either outcome. Unused registers become `undefined`.

A named async closure can carry up to 32 enclosing lexical environments.
The receiver must create the corresponding closures in its template.
Restoration replaces their captured values, so any other closures sharing
any of those environments also observe the restored state. Use a dedicated factory
for this purpose. Shared environments must stay shared and distinct ones
must stay distinct across transferred frames. Objects retain identity with
selected globals. Each slot must be an initialized parameter, `var`, `let`
or `const` referenced by the authorized function. Each environment may contain up
to 256 slots. Extra slots, unused intermediate environments, eval
extensions and nonportable values prevent capture. Each frame's references
to enclosing environments count toward the shared data budget. Shared
slots are encoded once.

For example, two async closures produced by separate calls to an inner
factory may share an outer counter and maintain private step sizes. The
receiver must run the outer factory once and the inner factory twice.
Creating independent counters in the receiver rejects the checkpoint.

Limits are 512 instructions, 512 handlers, 256 registers and 256 arguments per function.
Ordinary calls and method calls may appear before and after an await. Completed calls
are never repeated. A later global lookup uses the receiving template,
so install every helper that the resumed code needs. A callable already
held in a live register must itself be portable. Materialized
arguments objects and nonportable data reject capture. A suspended generator
requires an explicit entry in `CheckpointBindings::generators`.
Select all global data used after the await explicitly. A refused
capture leaves the original queue intact.

## Move a synchronous generator at a yield

Select global data roots and authorize the generator functions separately.
The receiver supplies matching code and prototypes. It validates the source,
layout and yield position, then resumes on the next iterator operation.

```rust
use otter_runtime::embedding::{OtterError, Runtime, SourceInput};

fn transfer() -> Result<(), OtterError> {
    let code = "function* counter(start){const delta=yield start;return start+delta}";
    let mut donor = Runtime::new();
    donor.run_script(
        SourceInput::from_javascript(format!(
            "{code} globalThis.it=counter(40);it.next()"
        )),
        "start.js",
    )?;
    let bytes = donor.context().global_object()?
        .snapshot_with_generators(&["it"], &["counter"])?;
    drop(donor);

    let template = Runtime::builder()
        .build_template(SourceInput::from_javascript(code), "worker.js")?;
    let mut worker = template.build_from_generator_checkpoint(
        &["it"], &["counter"], &bytes,
    )?;
    let result = worker.eval(SourceInput::from_javascript("it.next(2).value"))?;
    assert_eq!(result.completion_string(), "42");
    Ok(())
}
```

Keep checkpoint bytes private and verify their integrity and freshness.
Restoration skips earlier code and replaces captured bindings shared with
other closures. Use a dedicated template and retire the donor to avoid
duplicating effects. The snapshot preserves shared references, cycles and
work already charged. The host supplies any remaining global dependencies.

For `yield* inner()`, authorize the outer function and `inner` in the
generator list. Every active delegate must be a suspended synchronous
generator. The receiver checks its own intrinsic `next` method before
rebinding the cached method. The iterator chain resumes without calling
the factories again. After delegation ends, a subsequent direct yield
can travel with just the remaining active functions.

Drain pending jobs first when using `snapshot_with_generators`. Custom
delegates, async generators, extra iterator properties and arbitrary
native stacks are unsupported.
Run `cargo test -p otter-runtime --test generator_checkpoint` for handoff,
abrupt resume and rejection examples.

## Move a generator and pending jobs together

Use `CheckpointBindings` to authorize each role on both hosts. Omitted
lists default to empty. A Promise handler needs its own authorization
even if it is already listed as a zero-argument callback. An iterator
held only by a suspended async function can travel through that frame.
For example, a local `iter` can resume with `iter.next(delta)` after
`const delta = await 2` without exposing the iterator as a global.

```rust
use otter_runtime::embedding::{CheckpointBindings, OtterError, Runtime, RuntimeTemplate};

fn handoff(donor: Runtime, template: &RuntimeTemplate) -> Result<Runtime, OtterError> {
    let roots = &["log", "it"];
    let bindings = CheckpointBindings {
        callbacks: &["first"],
        reactions: &["step", "last"],
        resumes: &["wait"],
        generators: &["count"],
    };
    let bytes = donor.context().global_object()?
        .snapshot_with_bindings(roots, bindings)?;
    drop(donor);
    let mut worker = template.build_from_checkpoint_with_bindings(roots, bindings, &bytes)?;
    worker.run_microtasks()?;
    Ok(worker)
}
```

Choose receiver permissions locally. Keep the bytes in trusted storage.
The receiver restores a single graph, so a handler argument can reference
the same iterator as a global. A generator and an async function that
share a captured counter must also share it in the template. Restoring
into separate closures with independent counters fails. Use
`run_one_microtask()` to advance the queue once before another handoff.

## Goals

- Minimize allocations on hot paths.
- Make every expensive resource measurable.
- Bound each contiguous isolate work slice with explicit budgets.
- Keep host resources deny-by-default and budgeted.
- Preserve isolate ownership: one isolate owns one VM, one runtime state,
  and one GC heap.
- Prefer many small, observable pauses over rare unbounded pauses.
- Keep instrumentation cheap when enabled and default-off when detailed.

These principles are inspired by BEAM's production runtime discipline:
small isolated execution contexts, reduction-style accounting, scheduler
visibility, per-process memory pressure, and explicit treatment of large
off-heap data. Otter should borrow the resource model, not Erlang's
language semantics or actor API.

## Non-Goals

- Do not add actor semantics to JavaScript.
- Do not make all JS objects immutable or persistent.
- Do not make REPL design part of this runtime contract. REPL ergonomics
  are a separate product design topic.
- Do not add a JIT before the interpreter has compact bytecode, inline
  caches, and reliable resource accounting.

## Preparing an isolate template

Use `RuntimeBuilder::build_template` to run a trusted initialization script
once. Each restore creates a new isolate with a private copy of the prepared
default realm. The template is process-local, cloneable and safe to share
between threads.

```rust
use otter_runtime::embedding::{CallArgument, Runtime, SourceInput};

let template = Runtime::builder().build_template(
    SourceInput::from_javascript(
        "let count = 0; function next(step) { return count += step; }",
    ),
    "initialize.js",
)?;
let args = [CallArgument::Number(2.0)];
assert_eq!(template.call("next", &args)?.completion_string(), "2");
assert_eq!(template.call("next", &args)?.completion_string(), "2");

let mut session = template.build()?;
assert_eq!(session.call_global("next", &args)?.completion_string(), "2");
assert_eq!(session.call_global("next", &args)?.completion_string(), "4");
```

`RuntimeTemplate::call` restores one isolate per request and drops it
before returning the owned result. Use `Runtime::call_global` for a
stateful session. Both take a literal global property name and primitive
arguments. Declare the handler with a function declaration or assign it
to `globalThis`. A top-level `const` alone creates a lexical binding.
Strings pass as data without compiling a call expression. These calls run
the microtask checkpoint but do not await a returned promise or run timers.
To keep the original callable across global replacements, use
`session.global_function("next")`, `session.call(handle, &args)` and
`session.release_function(handle)` within the same session.

For dedicated isolate threads use `template.build_handle()`, or
`template.build_handle_async().await` from Tokio. Each instance starts
with fresh execution counters and JIT feedback. It inherits the builder's
capabilities, work limits and shared resource account. The temporary
initialization runtime releases its isolate slot before the template returns.
In-process snapshots reserve `ResourceClass::ExternalBytes` on the donor
account before copying heap pages. Cloning a template shares that reservation
until the final image owner drops. `template.heap_image_bytes()` reports these
buffers including page headers, gaps and four bytes per body with a
hook to detach donor-owned state, a finalizer or a destructor. These hooks
share one offset per body. Restore detaches donor state before tracing
any references and records terminal hooks for disposal. The same reservation includes four bytes per entry in
the VM index for ordinary shapes, constructor layouts, arrays, weak collections,
weak references, finalization registries and native functions. A body
with a page hook and a VM index entry contributes both offsets.
After relocation the VM uses these lists to rebuild private tables and
refresh array guards without scanning every heap object. Native entries
need adjustment only when the executable has moved. Capture counts shape
transitions once to size the private indexes on restore. Dictionary shapes
remain in the heap graph and have no entry in the ordinary shape index.

The image also includes a shared index of parent and child shape IDs.
Each edge adds 16 bytes to `heap_image_bytes()`. Its separate external
reservation lasts until the final template or restored isolate releases
the index. Dropping the template can therefore release the page buffers
while live isolates continue to use the index. Each isolate resolves IDs
through its own weak table, skips collected children and appends new
children locally. The index contains no heap pointers.

Use `ResourceClass::SnapshotRestoreBytes` to limit the total size of heap
images undergoing VM reconstruction on the same account. Each restore
reserves the image size before rebuilding names, code directories or pages.
The reservation includes the page hooks, VM repair offsets and shape edges counted by
`template.heap_image_bytes()`. It ends when the VM is ready or reconstruction
fails. A live isolate continues to count against the isolate limit.

For example, a 16 MiB limit admits two concurrent 8 MiB images. A third
restore returns `ResourceError::Exhausted` until one reservation ends.
The limit measures input volume. It does not bound elapsed time, include
temporary side tables or consume the guest's execution budget.

Use `ResourceClass::CompilationBytes` to cap the combined bytes of UTF-8
source and Wasm binaries being parsed, validated or compiled at once
across runtimes sharing an account. For example, two parallel 3 MiB inputs fit a 6 MiB limit. Another nonempty
input fails with `OtterError::Resource` until a compiler returns. A failed
parse also releases its reservation. Execution uses its own work budget.

The runtime charges scripts, module parsing, compiler hooks and deferred
function bodies. A deferred body charges the full source handed to its
compiler. Verified script cache hits bypass compilation. The VM admits
`eval` and `Function` inputs before entering the compiler hook, including
any cache lookup inside that hook. For background preparation pass the
same account to `PreparedScript::prepare_with_account`. Standalone
`PreparedScript::prepare` has no runtime account.

This limit measures input size. Use separate limits for retained sources,
generated code and execution work. Compiler scratch memory and elapsed
compile time can vary for inputs of the same size.

For embedded startup images, the decoder checks whether every table's
minimum encoded size fits the remaining bytes before allocating its
directory. Heap page spans must be aligned, sorted, disjoint and inside
the cage. Dormant code tables count against `SourceModuleBytes` from
decoding until the last dormant owner releases them. The executable
must still supply the trusted image. These checks do not make external
heap bytes safe to load.

Fresh VM heaps share an immutable table of GC tracing and cleanup functions.
An isolate that registers another type or hook gets a private copy. A running
background sweep retains its original table until completion. Allocation
counters, weak registries and host references belong to each heap.

Large arrays can occupy multiple
contiguous pages. Their backing storage counts toward both the retained
image and each restored heap's admission check. Code and per-isolate VM side tables are excluded
from this number. Restoring copies and relocates the heap, so allow memory
for each live instance. Startup images borrow their static page bytes.

During restore, the collector maps captured page numbers to destination
page numbers in a temporary table. The table spans the lowest to highest
captured page starts, at two bytes per page and at most 32 KiB per restore.
Gaps have no destination. Each body type receives the page map in its
restore handler and rewrites slots while they are live. An accessor cell
holds just the getter and setter values and needs a single pass.
An object relocates its fixed handles and live
inline properties. Its overflow slab relocates the remaining property
values when the collector visits the slab itself. Ordinary scavenges
still follow these values through remembered objects.
A body updates strong slots before its weak
entries so the weak table can find its relocated backing store. The collector
then revisits bodies that may derive addresses from other relocated cells.
New GC types get both visits by default. Set `IMAGE_TRACE_ONCE` only if
the first visit completes all updates, including any cached addresses.
This setting does not change tracing during ordinary collections.

The disposal list covers objects on restored ordinary old pages that
need a finalizer or destructor. It belongs to the live
isolate and retains no GC roots. Until the first full sweep these pages
are closed to allocation, so disposal can visit just the recorded objects.
New pages, young objects and large allocations use their normal walks.
If the destination needs additional hooks missing from the image, it uses
the full walk. The first full sweep or new finalizer registration discards the list
and restores the full disposal walk.

An isolate reserves its private 4 MiB property action table on the first
cache insertion or when JIT compilation requests the table address.
An empty lookup or collection leaves it unallocated. The 16 KiB of
replacement counters are allocated on the first full-set eviction. On macOS,
Otter requests anonymous writable pages so that repeatedly creating
isolates can avoid clearing a recycled allocation. Other platforms and
failed mapping requests use the zeroed Rust allocation. Both paths keep
the same row layout and stable table address for generated code.

The process keeps the first successfully resolved executable path for
`process.execPath` and the default argv. Later isolates reuse that path
even if the executable is renamed. Failed lookups are retried. Each
instance receives a fresh writable `process.env` proxy. With
`Permission::Deny` for the environment and no capability hook, building
the proxy skips host enumeration and ignores the builder's overlay.
A hook can grant individual names, so installing one enables filtering
at construction time. The built-in secret filters still take precedence.
Writes affect only the instance's JavaScript object.

A template shares the table of static native entry addresses and its
reverse index across restores. Looking up an existing address keeps that
storage shared. Registering a new address copies both tables into the
requesting isolate on its first write. Compiler threads read through their
own isolate's lock. Startup images rebuild the index once at decode time
after adjusting addresses for the current process.

Restored isolates share the immutable property-name index captured by the
template, including the names of built-in methods. A new name gets an ID
after that shared range in the requesting isolate. The JavaScript objects,
prototype mutations, symbol counters and cached key strings remain local.
A new snapshot reuses the existing index if no names were added. Otherwise
it stores a single combined index in the original ID order, keeping lookup
cost independent of how many times an isolate has been captured.

Linked modules decode property-name constants once. In-process snapshots
share those bytes and their offsets under the original module account.
Each restore owns an ID per constant slot and checks the captured IDs
against its own name index before reuse. Feedback, inline caches and
execution counters stay private. Startup-image chunks still decode on
first use. Strings used only as JavaScript values keep their existing
representation.

For a classic initialization script, `build_template` uses the default
compiler's `LazyNested` policy. It prepares bytecode for direct functions
such as a top-level request handler without invoking them. This moves
compilation and its memory charge into template creation, including for
unused direct functions. Nested bodies can still compile on first call.
Custom compile hooks and top-level await keep their own compilation paths.
Ordinary scripts run after restore retain their normal lazy policy.

A snapshot keeps the linked bytecode, the numbering of property cache
sites and the destinations of lazy functions compiled during setup. Each
restore starts with empty function slots, including functions called in
setup. A function's first execution or compilation request builds its local
control-flow tables, feedback and work counters. Functions compiled during
setup keep the compiled register layout and call flags. A later call can
reuse that bytecode without running the source compiler again.

Leave headroom in `SourceModuleBytes` for functions first used after
restoration. The initial restore pays for the directory and private slots.
A rejected block allocation leaves its slot empty and releases any partial
charge. A subsequent lookup can build the block once capacity is available.

On macOS, restoring a large in-process object that spans several GC pages
can share physical storage with its image until a write. Otter uses Mach
copy semantics for aligned 16 KiB blocks. Partial tails, unaligned buffers,
static startup images and other platforms use ordinary copies. If Mach
declines the copy, Otter copies the whole region directly. This is transparent
to JavaScript and the host. Heap limits always charge the full live size.

Large numeric tables are good candidates. Relocation writes into pages
containing references, and overwriting a table can make all its pages private.
The kernel decides how many physical pages to share.

Keep initialization synchronous and store reusable state in JavaScript
objects and closures. The script's microtask checkpoint runs before capture.
Pending timers, queued jobs, pending imports, explicit process exit and
thread-local native callbacks can prevent capture. Open I/O, suspended
execution and loader caches are outside the template. Shared Rust callbacks
retain their own host state across restores. Initialization side effects
occur once and are not rolled back on capture failure.

### Measuring template reuse

Run from the workspace root on macOS or Linux. The runner builds the release
benchmark by default. Pass two previously built executables as positional
arguments to interleave their measurements.

```sh
python3 benchmarks/embedding.py --rows 0 1024 4096 --threads 1 4 > /tmp/embedding.json
python3 benchmarks/embedding.py --direct --rows 0 1024 --threads 1 4 > /tmp/direct.json
```

With `--direct` both modes restore the same template. The `template`
scenario runs `lookup()` as a script and `direct` calls `call_global`.
`turn_p50_ns` measures the call after restoration, including name lookup.
`response_p50_ns` includes restoration and the call. The separate
`teardown_p50_ns` measures dropping the runtime. Throughput includes all
three stages. These percentiles are computed independently.

Each process runs one scenario. The fresh path initializes the table in every
new isolate. The template path pays `prepare_ns` once per process. After three
warmups the runner times 100 requests per worker, each in its own new isolate.
Response latency includes construction and a checked lookup. Throughput also
includes teardown. Peak RSS covers the entire process including initialization
and warmup. Compare medians across the five rounds and inspect individual
samples for noise. These numbers describe direct embedding in a warm process.
Dedicated handle threads and process launch are outside the timed requests.

To measure the property-name index, keep 16 restored isolates alive and
read two properties in each. The setup script generates the keys before
capture. The batch timer covers restore and the first script in each isolate.
Peak RSS includes preparation and the shared index, which lives outside
the GC page buffers measured by `heap_image_bytes()`.

```sh
python3 benchmarks/embedding.py --properties 16 --rows 1 1024 4096
```

To measure static bytecode names, initialize a catalog with distinct
Unicode property keys written directly in the source. Each isolate reads
the last key. The runner records the batch time, peak RSS and
`source_bytes`, the shared account's current `SourceModuleBytes` charge
with the template and all instances still live. This charge includes
code and metadata outside the spelling table.

```sh
python3 benchmarks/embedding.py --constants 16 --rows 1 1024 4096 16384
```

To measure a library that runs many functions during setup, use the
library scenario. The donor calls each generated function once. Each
restored isolate calls one separate handler that reads the library length.
The timer includes the first use of that handler. The setup calls are
outside the timed batch. `source_bytes` includes the shared module
and the private state of all live isolates.

```sh
python3 benchmarks/embedding.py --library 16 --rows 1 64 256 1024
```

In-process templates share the immutable regular expression program, literal
index and source text. Each restored matcher starts with fresh native tier
counters. Its generated code, scratch buffers and JavaScript `lastIndex`
remain local to the isolate. Startup images store the original UTF-16 code
units and matcher flags. Decoding rebuilds the program once per record.

To measure this path, prepare a table of distinct route patterns and run one
match per restored isolate. The timed batch includes the request script and
keeps every isolate alive for peak RSS measurement.

```sh
python3 benchmarks/embedding.py --patterns 16 --rows 1 64 256
```

To measure a cohort of eight live isolates, each with a million numeric
entries, run the following commands. The second command is an optional
macOS diagnostic that queries private copies in an 8 MiB GC test region.

```sh
python3 benchmarks/embedding.py --resident 8 --rows 1048576 --strides 0 16384 1
cargo test -p otter-gc --lib measure_private_pages_after_restore_and_write -- --ignored --nocapture
```

Resident mode builds isolates sequentially and retains them through the end
of the batch. Stride zero reads the first slot, stride 16384 writes every
16384th slot and stride one fills the table. Batch time includes restoration
and script execution. Peak RSS may count a shared page in multiple mappings.
Use the Mach diagnostic to check actual page copying separately.

## Resource Budgets

Every runtime turn can run under a `WorkBudget` policy. One monotonic work
counter covers these producers:

- bytecode instructions and generated loop backedges;
- native/runtime transitions;
- GC tracing and collection cycles;
- regular-expression backtrack points;
- microtask execution;

The policy also observes these resource dimensions:

- allocation bytes and allocation count;
- external/off-heap bytes;
- host operation enqueue count;
- maximum contiguous slice duration;
- optional stack depth and recursion limits.

The default policy is observational: it records exceedances for these
dimensions without changing JavaScript-visible completion. Embedders can opt
into hard rejection, which returns a structured `BUDGET_EXCEEDED` runtime
diagnostic at VM checkpoints, or cooperative yield, which closes the current
slice and resumes the same ECMAScript turn after host admission.

Budget exhaustion must not be modeled as an arbitrary internal crash. The
VM should distinguish:

- normal completion;
- thrown JavaScript exception;
- host/runtime failure;
- cooperative yield because the turn spent its budget;
- hard budget rejection when policy says yielding is not allowed.

The yielded turn retains ownership of its isolate and stays ahead of later
macrotasks, timers, and host completions. This preserves the required
microtask checkpoint. A synchronous run calls the OS scheduler. A direct
async run can share the executor thread with other isolates.

### Bounding a whole embedding session

Give each isolate a cumulative allowance when repeated calls or cooperative
yields must share one budget. For example, this host yields every time a
slice exceeds 10,000 units and stops execution once the isolate exceeds
one million units.

```rust
use otter_runtime::embedding::{
    Runtime, SourceInput, WorkBudget, WorkBudgetExceededAction,
};

let mut runtime = Runtime::builder()
    .work_budget(WorkBudget {
        on_exceeded: WorkBudgetExceededAction::Yield,
        max_work_units_per_turn: Some(10_000),
        max_total_work_units: Some(1_000_000),
        ..WorkBudget::default()
    })
    .build()?;
runtime.run_script(SourceInput::from_javascript("1 + 2"), "request.js")?;
let remaining = runtime.budget_report().remaining_work_units();
```

The allowance starts after bootstrap and spans realms, commands, and
microtasks on that isolate. Workers inherit the policy with separate counters.
Both Yield and Reject return `BUDGET_EXCEEDED` at the first enforcing checkpoint
above the total. Observe only records over-budget slices. Native operations
and compiled loops can charge batches, so allow for overshoot and set a
separate wall-clock timeout.

The report returns `None` for an unlimited budget and clamps the remaining
units to zero. Managed hosts can read it through `Otter::budget_report()`
at the latest published boundary. On a direct runtime, `set_work_budget`
changes the absolute ceiling while preserving previous charges.
`reset_work_budget_stats()` starts a new accounting period and restores the
allowance. Raising the ceiling allows subsequent calls. A rejected script
has already stopped and its earlier effects remain visible.

### Controlling guest time and Math.random

Use the same settings on `Runtime::builder()` and `Otter::builder()`. The
clock accepts Unix milliseconds in the ECMAScript Date range, including
times before 1970. A zero seed is valid.

```rust
use otter_runtime::embedding::{Runtime, SourceInput};

let mut runtime = Runtime::builder()
    .guest_time_millis(1_700_000_000_123)
    .math_random_seed(42)
    .build()?;
let result = runtime.eval(SourceInput::from_javascript(
    "[Date.now(), Math.random()].join(',')",
))?;
runtime.set_guest_time_millis(None)?;
runtime.set_math_random_seed(None);
```

The wall clock covers `Date()`, `Date.now()`, zero-argument `new Date()`,
`Temporal.Now` and the omitted date in `Intl.DateTimeFormat`. Time zones
still come from the host. Execution deadlines, work accounting and timers
continue to run on host time. Explicit date arguments retain their value.

A seeded isolate advances its own pseudo-random stream across calls and
mixes in the active realm ID. Equal seeds reproduce the same sequence for
the same order of draws and realm IDs. The direct setters change subsequent
reads. Passing `None` restores the respective host default. Runtime snapshots
and templates retain the current guest timestamp setting and the stream's
position at capture. Restores advance independently. These controls leave
cryptographic randomness, host I/O and asynchronous delivery order alone.

### Ordering asynchronous native results

For independent native operations on a managed isolate, use
`Otter::builder().ordered_host_completions(true)` or set the same option
on a `RuntimeBuilder` that builds a handle. The default delivers results
as they become ready. With ordering enabled, pending futures still run
concurrently, but the inbox receives their settlement jobs in admission
order. Rejections use the same queue. A cancelled admission leaves no gap.

An immediately ready future still settles in the calling turn. Script
timers, worker messages, dynamic imports and custom completion sinks keep
their own scheduling rules. A waiting result retains its original host
operation and queue credits. A slow first operation therefore delays all
later pending results. Leave ordering disabled when an earlier operation
depends on JavaScript observing a later result.

### Sharing one executor thread across direct isolates

Use `Box<Runtime>::run_script_with_yields` on a local executor. It consumes
the isolate and returns it with the outcome. The host can suspend one script
while another runs on the same thread, even if a decision waits for I/O.

```rust
use otter_runtime::embedding::{
    Runtime, SourceInput, WorkBudget, WorkBudgetExceededAction, WorkSliceDecision,
};

let build = || Runtime::builder()
    .work_budget(WorkBudget {
        on_exceeded: WorkBudgetExceededAction::Yield,
        max_work_units_per_turn: Some(10_000),
        ..WorkBudget::default()
    })
    .build()
    .map(Box::new);
let long = build()?;
let short = build()?;
let resume = |_| async { WorkSliceDecision::Resume };
let ((long, a), (short, b)) = tokio::join!(
    long.run_script_with_yields(
        SourceInput::from_javascript("let n = 0; while (n < 100000) n++; n"),
        "long.js", resume,
    ),
    short.run_script_with_yields(
        SourceInput::from_javascript("6 * 7"), "short.js", resume,
    ),
);
assert_eq!(a?.completion_string(), "100000");
assert_eq!(b?.completion_string(), "42");
```

At an optimizing backedge poll with a safepoint, a cooperative
pause first returns the active loop to its interpreter register window.
This works for a function already optimized at call time and for a loop
that entered through on-stack replacement (OSR). The host can resume at
the loop header or stop without executing guest cleanup. The poll charges
the work once. A scheduling pause leaves optimization feedback intact and
the loop remains eligible for OSR.

`WorkBudgetStats::optimized_entry_yields` counts these pauses for optimized
function calls, including generated calls. `optimized_osr_yields` counts
those from OSR. Both contribute to `forced_yields`.
`optimized_inline_yields` counts the subset that reconstructed inlined
calls. The interpreter stages those calls before the host decision.
Stopping drops them. Resuming completes each pending return once.
Outer physical callers can still own native frames.

Each live run reserves 16 MiB of `WorkerStackBytes` before compilation.
This is virtual stack capacity. Resident memory depends on stack use.
The VM keeps the interpreter, native calls, generated frames and GC roots
on a guarded stack. The stack stays on its original thread. Its addresses
remain process-local, so a suspended task cannot be serialized or migrated.
Avoid holding a blocking lock needed by another isolate across guest reentry.

A ready resume decision yields to the executor before the next slice.
Interrupts and the direct watchdog wake pending decisions. A stop returns
the isolate with an interruption error. Dropping the future cancels the
execution and releases the isolate. The dedicated `RuntimeHandle` path
below still parks its own thread.

### Letting an async host decide when to resume

Use `RuntimeHandle::run_script_with_yields` for a managed script whose next
slice depends on an external scheduler. The first slice starts immediately.
At each cooperative yield the host can await a permit on Tokio. For example,
a scheduler can grant a permit for each additional slice and close the
semaphore to stop the script.

```rust
use otter_runtime::embedding::{
    Otter, SourceInput, WorkBudget, WorkBudgetExceededAction, WorkSliceDecision,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

let engine = Otter::builder()
    .timeout(Duration::from_secs(5))
    .work_budget(WorkBudget {
        on_exceeded: WorkBudgetExceededAction::Yield,
        max_work_units_per_turn: Some(10_000),
        max_total_work_units: Some(1_000_000),
        ..WorkBudget::default()
    })
    .build()?;
let permits = Arc::new(Semaphore::new(0));
let scheduler = Arc::clone(&permits);
tokio::spawn(async move {
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        scheduler.add_permits(1);
    }
    scheduler.close();
});
let source = SourceInput::from_javascript("let i = 0; while (i < 2000) i++; i");
let result = engine.handle().run_script_with_yields(source, "job.js", |_| {
    let permits = Arc::clone(&permits);
    async move {
        match permits.acquire_owned().await {
            Ok(permit) => {
                permit.forget();
                WorkSliceDecision::Resume
            }
            Err(_) => WorkSliceDecision::Stop,
        }
    }
}).await?;
```

The callback receives cumulative `WorkBudgetStats` for the completed slice.
Resume preserves the JS stack and earlier effects. Stop returns
`OtterError::Interrupted`. Dropping the future disconnects a pending decision
or stops the command at its next yield. The command timeout includes the wait.
The cumulative limit and external memory limit still take precedence.

While paused, the dedicated thread retains the isolate, stack and heap.
Other commands on this isolate wait in order. Awaiting one of them from
the decision callback would deadlock. Use another isolate for independent
work. Ordinary script calls keep automatic cooperative yielding.

## Work Units

Otter counts execution in reduction-like work units. A unit is not
required to map one-to-one to a bytecode instruction; the useful property
is stable accounting at low overhead.

Initial charging rules:

- simple register bytecodes are cheap;
- calls, native calls, property slow paths, proxy traps, eval, module
  loading, and iterator/async machinery charge more;
- loop backedges and basic-block entries are preferred accounting points
  once compact bytecode has block metadata;
- allocation charges both work units and bytes;
- regular-expression backtrack points charge the same work ledger, and
  every search also has a finite engine-local ceiling.

The dispatch loop must not perform expensive accounting on every opcode if
that becomes measurable. Use block-level or backedge counters where the
bytecode format supports it.

## Allocation Discipline

Hot execution structures must be compact and allocation-free where
possible:

- execution bytecode must not store per-instruction `Vec` operands;
- property names in hot paths should be atom ids, not allocated strings;
- native calls should receive borrowed argument views, not owned vectors;
- call frames should keep hot state separate from cold exception/async
  state;
- ordinary objects and arrays should allocate in young space once all roots
  and containers are fixup-safe.

Mutable builders are allowed during compile/link/bootstrap, but published
execution products must be frozen, compact, and deterministic. Treat this
like a transient-builder discipline:

```text
mutable builder -> frozen execution product -> shared read-only use
```

Do not leak builder-only structures such as `Rc<RefCell<_>>`,
`HashMap<String, ...>`, or `Vec<Operand>` into runtime hot paths.

## External Memory

Memory outside GC cells must be accounted as part of runtime pressure.
This includes:

- `ArrayBuffer` and `SharedArrayBuffer` backing stores;
- string backing storage and rope/flattening payloads;
- retained source text;
- bytecode cache blobs;
- JSON parse source slices;
- native module buffers and host resources.

External memory should be able to trigger GC or budget rejection before
the host process becomes memory pressured. Large/off-heap data needs
separate counters because GC heap usage alone is not enough to describe
resident memory. Shared backing stores that can be dropped away from the
mutator thread must report releases through heap-owned shared accounting state
instead of mutating isolate-local heap counters directly.

## Host Operations

Host work is part of the resource model.

Native and hosted APIs must:

1. validate permissions on the isolate thread;
2. charge the budget before opening resources or enqueueing work;
3. copy owned host data out of VM values;
4. run host work without VM/GC handles;
5. post owned completion data back to the isolate;
6. settle JS promises or callbacks on a later mutator turn.

CPU-heavy native work must either be demonstrably fast, budget-charged, or
moved to a host worker lane. Long native work must not block isolate
responsiveness.

## Event Loop Fairness

Microtasks are VM work and must be budgeted. A recursive
`queueMicrotask` chain or promise reaction storm must not run forever in
one checkpoint.

Runtime drive modes should remain deterministic:

- one tick;
- run until idle;
- run until promise;
- shutdown.

Budgeted execution adds another observable state: yielded but resumable.
The event-loop layer should be able to requeue yielded JS work without
losing pending timers, host completions, interrupts, or diagnostics.

## Observability

The runtime must expose cheap aggregate counters suitable for tests and
production diagnostics:

- work units executed;
- regular-expression backtrack steps included in those work units;
- collector work included in those work units;
- forced yields;
- max contiguous VM turn duration;
- allocations and allocated bytes;
- external/off-heap bytes;
- host-operation enqueues from VM work;
- GC count, GC time, reclaimed bytes;
- pending commands, timers, host ops, dynamic module jobs, and microtasks;
- cancelled or rejected host work;
- budget rejections.

Detailed traces and profiles should stay opt-in and use standard formats
where practical. The default product path should not maintain expensive
per-op telemetry.

## Implementation Rules

- New runtime work that can consume CPU, heap, off-heap memory, host
  resources, or event-loop turns must define how it is budgeted.
- New external memory owners must use explicit accounting.
- New native APIs must not retain VM values across async boundaries.
- Redirecting or retrying host APIs must authorize the exact next target before
  starting that effect; an initial authorization is not transferable.
- Async transport providers should return one effect/result hop so runtime
  policy, cancellation, resource accounting, and loop bounds stay centralized.
- New bytecode/runtime hot-path structures must separate builder state from
  frozen execution state.
- New diagnostics/profiling fields should be machine-readable.
- Changes to budget, yield, host-op, or external-memory behavior must update
  this page in the same patch.

## Acceptance Tests

Runtime-resource work is incomplete until it has tests or benchmarks for:

- CPU-heavy loop under a small work-unit budget;
- recursive microtask chain under the same work-unit budget;
- timer or host completion competing with CPU-heavy JS;
- allocation-heavy object/array workload under heap budget;
- large `ArrayBuffer` or string workload under external-memory budget;
- cancellation or rejection of host work without leaked pending promises.

## See Also

- [Engine Architecture](/otter/engine/architecture/)
- [Event Loop And Async Boundary](/otter/engine/event-loop/)
- [GC API](/otter/engine/gc-api/)
- [Startup Performance](/otter/performance/startup/)

### WebAssembly work and cancellation

With the Web APIs installed, each unit of Wasmtime fuel consumed by a
WebAssembly start function or export counts as one VM work unit. The driver
settles fuel before entering an imported JavaScript callback and grants
the remaining allowance on return. Traps also consume work. Fuel measures
engine operations and does not predict elapsed time.

Use a rejecting work limit, a cumulative work cap or a host interrupt to
stop a runaway loop. An interrupt advances the active realm's Wasmtime epoch
so a loop can stop without calling a JavaScript import. Local task switching
is deferred while Wasmtime owns thread-local trap state, including during
imported callbacks. A yield-only policy cannot preempt a synchronous Wasm
loop. The fuel counter excludes Wasm compilation, linear memory and asm.js.

### WebAssembly memory

The Web API store charges accessible linear memory to
`ResourceClass::ExternalBytes` on the runtime's account. Each standard
page consumes 65,536 bytes. A shared account caps the combined use across
isolates, including existing external allocations such as ArrayBuffers.
An imported memory keeps its original charge. Reading `memory.buffer`
creates a separate snapshot.

A failed growth returns `-1` inside Wasm and throws a `RangeError` from
JavaScript. The store owns its memories until teardown, including those of
an instance whose start function trapped. Dropping a JS wrapper alone
does not free this capacity. Calling the memory constructor, reading
`buffer` or calling `grow` from an import while the same store is active
throws a `WebAssembly.RuntimeError`.

WebAssembly tables use the same account. Each slot costs one pointer
width for both function and external references, independent of allocator
capacity. Imported tables share the original charge. Growth returns the
previous length on success. A capacity denial throws a `RangeError` from
`Table.prototype.grow` and returns `-1` from Wasm `table.grow`. Table
access from an import while the same store is active raises a runtime
error. Wasmtime may allocate additional GC storage for external references.

### WebAssembly compilation

The constructor, `compile`, `validate` and byte-based `instantiate` borrow
the selected buffer range synchronously. The account holds its
`CompilationBytes` charge only during validation or compilation. An
insufficient limit surfaces as a host resource error. Instantiating an
existing module requires no input reservation.

`GeneratedCodeBytes` covers the complete loaded Wasmtime image, including
machine code, data and metadata. It shares the host account with Otter's
own JIT. Wasmtime reports the exact image range after compilation. Otter
charges that range before returning a module or running a start function.
A denied image is dropped and the host receives a resource error. Validation
alone creates no image.

Clones and repeated instantiations of one module share a charge. If the
module never passes import checks, collecting its final wrapper releases
the charge. Once a store registers the module, the store keeps the charge
until teardown, even if a start function traps.

For asm.js, the translated Wasm binary consumes `CompilationBytes` while
Wasmtime compiles it. All exports of the linked instance share the image
charge. A quota refusal leaves a transferable heap transferable.

These limits exclude virtual address reservations and compiler scratch
space. A retained image limit cannot bound peak memory during compilation.
