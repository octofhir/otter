---
title: "GC API"
---

Otter's active GC is moving, generational, and isolate-local. Normal
engine and extension work should use the safe context API rather than raw
collector internals.

The landed contributor API is the safe context surface. Trace
derive/macros must generate normal trace code over the safe visitor path;
do not invent a macro-first GC API that exposes raw collector internals.

## Handle Tiers

- `Local<'gc, T>` is a stack-scoped root created by a handle scope.
- `EscapableHandleScope<'gc>` is the explicit way to return one
  `Local<'gc, T>` from a nested scope.
- `Root<'iso, T>` keeps a body alive until the root drops or the session
  ends. Read the current payload with `root.read(&session, |body| ...)`.
  A reference to the body cannot escape this callback.
- `Weak<'iso, T>` is a weak handle. It can only be upgraded through a
  matching `GcSession<'iso, '_>`. A minor collection updates a surviving
  target in place. A successful upgrade returns an independent strong
  root. A dead target upgrades to `None`. Clones share one weak
  slot, released when the last clone drops.
- Raw `Gc<T>` handles are VM values, not persistence handles. Do not
  store them across async, worker, or host-operation boundaries. A branded
  root also stays within its synchronous session. Return owned data from
  the callback when results must outlive the session.

## Native Context

Native functions receive `NativeCtx<'_>`. Use `ctx.scope` and
[scoped operations](/otter/extensions/handle-scopes/) to build JavaScript values.
Use `ctx.reserve_external(bytes)` to account for native memory. A reservation
can trigger collection, so root inputs before requesting it.

`NativeCtx::heap()` borrows the heap for inspection. Direct access through
`heap_mut()` is currently public and requires the caller to manage rooting
and barriers. The session API handles rooting for synchronous native work.
For example, the following callback keeps a body alive through a weak
upgrade and returns an owned result.

```rust,ignore
ctx.with_gc_session(|mut session| {
    let root = session.alloc(MyBody::default())?;
    let weak = root.downgrade();
    let retained = weak.upgrade(&session).unwrap();
    drop(root);
    let count = retained.read(&session, |body| body.count);
    Ok::<_, otter_gc::OutOfMemory>(count)
})?;
```

The session owns separate strong and weak arenas. Allocation and weak
upgrade publish a strong slot before returning. Only strong slots enter
marking and relocation. The callback cannot import an arbitrary handle
or replace the heap. Returning or unwinding releases the entire arena,
including any forgotten slots.

## VM root storage

The heap retains a publication of the VM local handle buffer from bootstrap
or restore onward. Each local stores its owner and index. Growing the buffer
leaves those identities intact. A scope truncates its own range on exit.
Frame input queues use the same buffer ownership model for the duration
of a turn. Both buffers release their borrows before a safepoint.

Marking reads the live values through a shared borrow. Relocation takes
an exclusive borrow and rewrites each value in place. The interpreter root
walker skips these buffers so a collection visits each slot once.

## Mutation

Do not call write barriers directly. Store the value first, then record
the store through `GcHeap::record_write`. The
stored value implements `GcStore`, and the heap records every outgoing GC
edge without exposing raw slot pointers:

```rust,ignore
let stored = value.clone();
heap.with_payload(parent, |body| {
    body.field = value;
});
heap.record_write(parent, &stored);
```

This is the reference pattern used by object properties, array elements,
Map/Set entries, promises, generators, upvalues, and finalization
registries.

For containers that can hide GC edges, implement or reuse `GcStore` so the
heap sees every outgoing edge without exposing raw slot pointers to the
caller.

## Escaping Locals

Use `scope.local(gc)` before an allocation and reload with `local.get()`
afterwards. Cloning a local shares its slot; it neither pushes a second
root nor extends the scope's lifetime.

Use `EscapableHandleScope` when a helper opens a nested handle scope and
needs to return one rooted value to the caller's scope:

```rust,ignore
let parent = otter_gc::HandleScope::new(heap.handle_stack());
let escaped = {
    let inner = otter_gc::EscapableHandleScope::new(&parent);
    let local = inner.local(gc_value);
    inner.escape(&local)
};
```

The runnable copy of this pattern is covered by
`crates/otter-gc/tests/book_gc_api_examples.rs` and the
`EscapableHandleScope` rustdoc example.

## External Memory

Memory outside GC cells must be accounted with an RAII reservation:

```rust,ignore
let mut backing = heap.reserve_external(16 * 1024)?;
backing.resize(32 * 1024)?;
drop(backing); // releases the reservation
```

This covers typed-array backing stores, host buffers, large module source
caches, and native resources.

External memory is part of the runtime resource budget, not just a GC
implementation detail. Large `ArrayBuffer` stores, string backing storage,
retained source text, bytecode cache blobs, JSON source slices, and native
buffers must be visible to runtime pressure so the engine can collect,
yield, or reject work before resident memory grows without bound. See
[Runtime Principles](/otter/engine/runtime-principles/).

The runnable copy of this pattern is covered by
`crates/otter-gc/tests/book_gc_api_examples.rs` and the
`ExternalMemory` rustdoc example.

## Worker And Async Boundaries

Never send `Gc<T>`, `Local<'gc, T>`, `Root<'iso, T>`, `Weak<'iso, T>`,
`RuntimeCx<'_>`, `NativeCtx<'_>`, or VM `Value` into worker messages or
Rust futures. Use owned structured-clone payloads, transferable metadata,
or host-owned byte buffers. Re-enter the isolate with an owned completion
and only then touch JS values.

## Trace Ergonomics

All body registrations use `SafeTraceable`. The table checks the Rust type
as well as its tag. Use `registered_as::<T>()` to test a layout before batch
allocation. Two Rust types can declare the same numeric tag.

`Gc<T>` and `Local<'_, T>` preserve the exact payload type, including
lifetime distinctions in function signatures. For a current erased handle,
`heap.cast_raw_if_type::<T>(raw)` checks registration and active region
ownership before reading the tag. This rejects another heap's pages and
inactive nursery pages. The check cannot distinguish consecutive objects
at a reused offset. Always reload the handle from its root after a safepoint.

Use `#[derive(Pelt)]` for ordinary VM bodies. Manual implementations of
`SafeTraceable::trace_slots_safe` take `&mut self` and `&mut BodyTracer<'_>`.
Pass each strong handle as `visitor.handle(&mut self.child)`. The tracer
skips nulls and can rewrite the field before returning. Passing a copy
loses that update. For a tagged `Value` use `PeltField::pelt_trace`.

Marking, snapshot inspection and allocation barriers consume target copies.
Evacuation and image relocation can update the lent field synchronously.

A tagged `Value` occupies eight bytes in the VM and generated code. A
`Gc<T>` field occupies four. After classifying a tagged word, marking uses
the offset from that same load. On little-endian targets relocation visits
the low four bytes of the actual cell, not a temporary, preserving the
upper bits. Neither representation removes tag or bounds checks.

The allocator visits its pending payload by mutable borrow before moving
it into the heap. Override `trace_pending_slots_safe` for variable layouts:
visit all fixed strong fields but never read trailing storage before it exists.
For a field that accepts several payload types, `Gc::erase` preserves a
four-byte strong handle without exposing a readable payload. Trace it with
`visitor.handle` like any other handle. Only collector internals can visit
an arbitrary compressed word.

When growing a variable layout, root the source and new inputs, not a copy
of each entry. For example, shape key tables read the parent chain or table
in the destination initializer, after any collection. The allocator then
records the initialized edges before publishing the new cell.

Borrow a body inside `read_payload` and return owned data, not a reference
into the cage. For a variable-sized result, use the allocator's initializer
to fill the final cell. BigInt operators first try an allocation that cannot
collect. On refusal, they root the operands before the collecting attempt
and read them again in the initializer. The kernel runs once on success,
never on refusal. No writable digit slice escapes the initializer.

Fallible allocation rejects a header, body and aligned tail that together
exceed the 32-bit cell size with `OutOfMemory::AllocationTooLarge`.
`try_alloc_trailing_no_collect_or_return` instead returns the input payload
on failure. Group placement requires a valid, previously sized carve.

## Allocation-site feedback

Each heap owns a directory of allocation sites. Site zero means untracked.
Registration initializes a fixed chunk before publishing an ID. Generated code
can keep a record address only while its directory lives. Never use a site ID
as an object handle or transfer a record address between isolates.

The mutator records births. During a minor collection, workers borrow the same
directory and merge local survivor counts atomically. Only after they join
can the collector decide placement and clear counts. The directory does not
allocate a pointer list on entry to a collection.

Run `cargo run --release -p otter-gc --example site_pauses` without stress
to sample one hot site and 1,024 sites. Each CSV row reports nanoseconds for
8,192 counter updates, 8,192 allocations with half the objects rooted, a
minor collection, and a full collection after dropping those roots.
Registration runs once per configuration; its time repeats in each row.
These timings exclude JavaScript execution and are not engine throughput.

## Page ownership during evacuation

The collector initializes the complete page header before reading it, including
when reusing a standby page. Bump allocation and header updates require an
exclusive page borrow. Each evacuation worker takes a distinct destination
page from a locked iterator and then allocates without locking until the page
fills. Promotion into old space remains serialized. Workers borrow the trace
table for the collection; no worker owns the heap.

## Parallel pauses

A synchronous collection lends two closures to `GcThreads::run`. Only the
collecting thread can use the first closure, so it can drain the original
marking worklist in place. The second closure is shared and must be `Sync`.
Helpers join while the job is open. The collector closes admission and waits
for joined helpers before either borrow expires. The collector must be able
to finish without any helper. Background marking and sweeping outlive the
posting call and require their own explicit join.

Run `cargo run --release -p otter-gc --example parallel_mark` without stress
to time full collections with 96,000 live old objects. Each CSV row includes
root scanning and sweeping, not just marking.

## Internal Only

The collector visits handle-stack locals and the heap's typed roots.
`RootStorage::mark` reports copies of strong edges from a shared borrow.
`RootStorage::relocate` requires an exclusive borrow. A `RootArena` applies
each pass to its dense live records, leaving stable keys and free slots intact.

The VM stores the null-prototype shape chain and unit-string slab as plain
typed handles. Snapshot capture visits a copy in fixed field order, including
null handles. Restore installs the decoded fields after validating the walk.
The heap also owns the persistent host table and the temporary arenas used
by `NativeScope::with_pending_values`. They participate in collection even
when no interpreter turn is active. Only the weak-reference cell is a
strong root for a weak entry. Weak observations resolve after the ephemeron
fixpoint. A restored heap starts with fresh dynamic root identities.

An activation publishes its owned `FrameRoots` queue for the duration of a
turn. Detached allocation publishes the same queue. The collector borrows
the queue immutably for marking and exclusively for relocation. Neither
phase follows a pointer to the activation stack. Minor collections forward
queued inputs before runtime roots. Full marking visits them last.
Runtime sources implement `ExtraRootSource` and also receive weak and
observation callbacks.

Nested scopes share an existing publication of the same source. Each new
publication ends on return or unwind, keeping pause walks linear.
The queue stays alive even if the staging handle is dropped.
An active dispatch still requires a stationary interpreter and stack.

Pending and in-flight microtasks stay in queue-owned storage. The collector
borrows each generation exclusively during relocation. Release read guards
on cold frame records before any safepoint. Once a frame is suspended,
its registers, arguments and detached cold record belong to the continuation.
The same field walk updates moved references and records edges when the
frame is installed in an old generator or async continuation.

Pending exceptions, completed async results and the last RegExp input
live in writable root cells. The symbol registry lends its entries
exclusively during forwarding. Well-known symbols have one handle cell
per tag in declaration order. Their descriptions live in old space and
are reloaded from the symbol bodies after snapshot restore.

Realm intrinsics keep each prototype, callable and accessor handle in a
`RootCell`. Collection skips null handles. Snapshot restore walks the same
slots in the same order, including empty cells. This lets a fresh realm
receive every restored handle without writing through a shared reference.

The active and parked globals, function property bags, prototype overrides
and bare function prototype slots also live in `RootCell` storage.
`Interpreter::global_this()` returns a copy, not a root. Reload it after
allocation or put it in a handle scope. Generated calls read the active
cell directly; switching realms swaps the contents at that address.

Global lexical bindings and load caches own separate cells for the same
upvalue. Collection updates both copies, including those in parked realms.
The compiler reads a copy of the binding under the heap read guard and
never borrows a writable root from the shared table.

Tagged templates cache a rooted array in the source realm, keyed by
chunk and site. Lookup enters that realm even on a hit. The frozen array
keeps its raw strings alive through its own `.raw` property.

String and BigInt literals keep stable boxed cells. The compiler receives
a copy for validation and the cell address for generated loads. Minor GC
visits the young subset; full GC and the root census visit every cell.
The decimal and `typeof` string tables use transparent cells with the same
word spacing as generated loads.

Iterator prototypes use the same ordered set of root cells for the active
realm, parked realms and snapshots. Each iterator traces its own prototype
override and property bag, even after exhaustion. Changing either edge
requires a write barrier. The default prototype is implicit; an explicit
JavaScript null prototype is a different state.

Active and parked realms trace module environments, namespaces, metadata,
initialization closures, evaluation gates and cached errors in their owning
cells. A dynamic import token retains the promise body in the registry
until settlement or cancellation. Never pass a temporary promise value
to a visitor that may rewrite its slot.

A scheduled timer keeps its callback, arguments and async context in VM
root cells. The host holds only a token. Delivery moves the live values
into a handle scope before switching realms or removing an immediate.
Cancelling a timer inside its callback cannot invalidate the arguments.
Rejection checkpoints also trace the promise and its async context while
the notification is pending or awaiting a late handler.

During a synchronous drain, keep the iterator, cached next method and
previously yielded values in the handle scope. Reload them after getters
or callbacks. Likewise, keep descriptor values and accessors in scoped
handles until the defining operation finishes. An absent field and a
present field containing undefined must remain distinct.

`ExtraRootSource::trace_extra_roots` receives a `RootTrace`. Use
`trace.handle(&cell)` for a compressed handle in a `Cell`. In the VM,
`RootCell::trace_extra` handles both tagged values and typed handles.
Marking reports copied edges. Relocation forwards a copy and writes the
new handle back to the owner. Never keep a slot address in a visitor.

The handle arena, persistent roots, timers and pending imports use this
typed walk directly. Persistent weak entries trace the `WeakRef` cell,
never the target as a strong edge. The cold frame pool and both microtask
deques borrow owned records for the pause. Their `FrameEdges` walk
reports a copy on mark and updates the actual field on relocation.
Release all queue and frame borrows before running JavaScript.

An allocation stub publishes its spill map and local argument cells for
the call. Array growth owns the receiver and pending element during
reservation. JSON parsing keeps source text in Rust storage and traces the
prototype, enclosing containers and pending fields during dictionary growth.

Full marking reads pinned layout, constructor, array boilerplate, regexp
and property transition cache edges by value. They are old-space objects,
so minor collection does not visit these caches for relocation.

A compiled operation borrows one `RuntimeCall` from the trampoline. Binding
checks the published frame and its windows. The VM, stack and frame have
separate non-copyable entry tokens. Borrow only the service needed for the
operation. A checked frame view cannot outlive its token borrow. Keep source
metadata separate from mutable VM access, and reload managed values from
their roots after reentry. A direct intrinsic must release its VM borrow
before binding a fallback call.

Published frames keep SELF, `this`, `new.target`, the arguments cache and
construction roots in transparent cells. Only a constructing frame has
an initialized construction suffix. The interpreter and generated code
use the same offsets. Detached stacks follow caller links once without
updating depth caches. Register and argument windows can overlap: borrow
one cell at a time, never an exclusive slice. The safepoint recipe selects
initialized spill homes. Marking reads copies. Forwarding writes only
changed root words, preserving immediate values bit for bit.

A `RegisterWindow` never yields a slice of `Value` or a reference to
an individual value. Reads and bytecode argument access return copies.
Reload after a safepoint. The dispatch loop operates on cells, and a
step tracer can read copies through `StepEvent::register` or iterate
with `StepEvent::registers` without allocating a snapshot per instruction.

Runtime and realm roots use `RootTrace`. Marking visits copied edges.
Relocation updates typed cells, including cached symbol descriptions and
compiled constants. Pinned shapes and constructor families participate
only in marking. Snapshot capture and restore walk the fixed typed
positions in the same order, including empty cells.

Snapshot roots and side records carry inert `ImageOffset` coordinates.
During page adoption the collector records live object starts in a bitmap.
`Relocation::handle` checks the destination heap, exact object start and
registered Rust type before publishing each populated handle. The map
expires before a sweep or a destructive cell trim can invalidate it.
Page bytes and internal body fixups still require a trusted image.

Use `RawGc::offset` for diagnostics. Integer offsets cannot construct a
`RawGc` through the public safe API. `Value::from_immediate_bits` rejects
cell words. Keep live handles rooted across allocations and reload them
after collection.

Bound argument prefixes, native captures and shared unit strings use a
private value slab. Initialize its words through an exclusive payload
borrow and publish the new length after the copy. The owner records
each outgoing edge before returning. Readers get copies. A native call
can borrow a window of cells while the callee keeps the slab alive.
Collection can rewrite those cells, so reload each argument after a
safepoint.

`GcHeap::with_always_allocate` suppresses allocation-triggered collections
for the callback and restores the previous state on unwind. Explicit
collections still require live roots. A layout-changing mutation holds the
old object's layout lock during marking. If the callback unwinds, the
collector schedules a final visit to a changed black object before
releasing the lock. The caller still owns the generational write barrier.

For engine allocation code, `PendingRoots` borrows a `BodyTracer` for each
collection. Lend the pending handle with `trace.handle(&mut owner)`.
When the initializer also needs the handle, use `Cell::from_mut` and
`trace.handle_cell` and reload the cell inside the initializer. No
callback runs on an allocation that needs no root walk.

Do not derive writable slots from shared references. For a pending write,
lend the actual mutable input to the allocator and use its relocated value
for both storage and the write barrier. For example, a weak map must reload
both its key and its value after growing the table.

Run `python3 scripts/dev/gc_unsafe_audit.py` to count compiler diagnostics
by file in the GC and VM libraries for the host target. This excludes test
builds and cannot detect a pointer cast that discards a shared borrow.
Review the provenance of each writable slot separately.

The following are collector or audited VM-adapter internals:

- `RawGc`
- `TraceTable`
- atomic relocation slots borrowed for one collector callback
- `GcHeap::write_barrier_raw`
- direct handle-table mutation
- context-free weak upgrades

Raw collector types are not re-exported from the root `otter_gc` API.
Audited VM adapters may import `otter_gc::raw::*`; contributor code should
treat that module as unavailable. Compile-fail gates reject root-level raw
imports and direct raw barrier calls.
