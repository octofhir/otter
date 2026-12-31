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
  Use `local.read(&heap, |body| ...)` to reload the current slot after an
  allocation. It checks the issuing stack and heap before lending the body.
  Use `local.update(&mut heap, |body| ...)` for scalar changes. Record each
  new outgoing edge with the write barrier when changing references.
  Allocation initializers receive an `InitRead` view. Use
  `read.read_local(&source, |body| ...)` inside the initializer so a collection
  during allocation cannot leave you reading a saved offset.
- For repeated reads, `local.borrow(&heap)` and `root.borrow(&session)`
  return a four-byte `GcRef<'_, T>`. Use `view.read(|body| ...)` for each
  read. The view borrows both the root and the heap or session. Rust rejects
  using it after a collecting operation. Borrow again from the same root
  after allocation or collection to see its updated location.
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
  keep a copied offset across a collecting allocation. A stale header can
  be detected until the slot is reused. Another object of the same type
  can then occupy that offset. Always reload from a traced root.
  Never carry raw handles across async, worker, or host-operation boundaries. A branded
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

Both `session.alloc` and `session.alloc_old` take `SafeTraceable + Send`
inputs. This excludes fields containing mutator-local handles such as
`Gc<T>` or `GcEdge`, even inside a container. It also excludes `Rc`.
The resulting roots stay bound to this session. Keep references to
other objects in their own roots and never encode offsets as integers.

The following callback keeps a body alive through a weak upgrade and
returns an owned result.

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

Use a rooted field store for a new outgoing edge. The heap records the
edge before changing the owner. Use `local.update(&mut heap, |body| ...)`
for scalar changes that introduce no new edges.

For containers that can hide GC edges, implement or reuse `GcStore` so the
heap sees every outgoing edge without exposing raw slot pointers to the
caller.

## Escaping Locals

Use `scope.alloc(&mut heap, value)?` or `scope.alloc_old(&mut heap, value)?`
to allocate directly into a traced slot. After a collection,
`local.read(&heap, |body| ...)` reloads the current body. Cloning shares
the slot. Use `inner.duplicate(&local)` for an independent slot in a nested
scope of the same heap, or `inner.null::<T>()` for an empty slot.

For a temporary identity, `local.observe(&heap)` produces an `Observed<T>`
that does not keep the object alive. Its `read`, `update` and `root` methods
return `None` on another heap or after the observation expires. A saved
`Gc<T>` cannot distinguish an object from a later occupant of its address.

For repeated reads, keep `local.borrow(&heap)` until the last read. Rust
rejects collecting while that view is still in use.

Use `store_field` to replace a typed edge. The collector reloads both roots
after any intervening collection, checks them before changing the owner and
runs the write barrier on that owner, even for a field behind a box.

```rust,ignore
use otter_gc::gc_field;

parent.update(&mut heap, gc_field!(Node, count), |count| *count += 1);
parent.store_field(&mut heap, &child, gc_field!(Node, next));
parent.store_optional(&mut heap, &child, gc_field!(Node, sibling));
child.store_root::<Roots>(&mut heap, gc_field!(Roots, current));
```

The update callback receives only the selected primitive field. It cannot
replace a traced edge or modify another field through the owner.
A null source clears an optional field. Use `store_root` for a field of the
isolate root set. Each operation finishes the write before returning.

Use `EscapableHandleScope` when a helper opens a nested handle scope and
needs to return one rooted value to the caller's scope:

```rust,ignore
let parent = otter_gc::HandleScope::new(heap.handle_stack());
let escaped = {
    let inner = otter_gc::EscapableHandleScope::new(&parent);
    let local = inner.alloc(&mut heap, MyBody::default())?;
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

## Rust payloads owned by the isolate

The VM stores dynamic native closures, compiled regular expressions,
Temporal records, buffer owners and opaque host object data in typed pages.
A monomorphic field holds a four-byte key. The
page owns the Rust value, including its alignment and drop glue. Only the
GC body moves during nursery evacuation. A matcher borrow ends before
the next mutable heap operation. Match scratch retains the number of
capture slots needed to read the result after the borrow ends.

The key selects a slot within one heap and one Rust type. The low 24 bits
are a one-based slot number. The high eight bits identify the occupancy.
Release invalidates the key before running the destructor. A slot retires
permanently when the counter reaches its limit. Empty pages can release
their payload storage while retaining this history. The first page stays
allocated for reuse until all its slots retire.

Use `PageKey<T>::install` when allocating a wrapper for a Rust record.
It registers cleanup before allocating the wrapper and retires the slot on
allocation failure. A `HostSlots` borrow permits individual edits without
allowing replacement of the table. Keep each key inside its owning isolate.

A host object sidecar can hold many different Rust types. Its
`ErasedPageKey` pairs the generation and slot with operations selected at
installation. The page stores the concrete Rust value. A failed object
allocation releases the reserved slot, as does a rejected attempt to
restore an already populated object. Host records with JS edges and
mapped arguments stay directly traceable by the sidecar. The snapshot
writer omits both kinds and restore starts with an empty field.

For local ArrayBuffers a single page slot owns both the byte storage and its
external memory charge. The wrapper publishes the base and length used by
native code. Resize refreshes both fields before returning. Detach clears
the cache and takes the key before releasing the slot. A keyed buffer
rejects detach. Each shared wrapper holds one page key for its own strong
reference. Reclaiming that slot leaves other isolates' references live.

Keep JS references in the traced body or its capture slab. The marker
does not traverse Rust values in the arena. Install the release hook with
the body registration and release the key if allocation fails. Snapshot
restore installs native closures at their captured keys and assigns fresh
keys to rebuilt regular expressions. Arena keys cannot validate a saved
GC offset. Keep a traced root whenever a cell must survive a safepoint.

## Parallel visits

During a pause, helpers can borrow a complete payload exclusively only
when the type opts in with `PARALLEL_TRACE`. Constructing
`ParallelTrace::<T>::ENABLED` requires `T: Send`. A marking helper
can also use the type's registered read-only atomic snapshot. If it
cannot complete that read, the collecting thread processes the gray
entry. Nursery helpers hand back copies and remembered parents that
require a thread-local visitor. The collector drains those queues before
processing weak references. Only the owning thread releases arena keys.

## Trace Ergonomics

All body registrations use `SafeTraceable`. The table checks the Rust type
as well as its tag. Use `registered_as::<T>()` to test a layout before batch
allocation. Two Rust types can declare the same numeric tag.

`Gc<T>` and `Local<'_, T>` preserve the exact payload type, including
lifetime distinctions in function signatures. To keep a temporary identity without its
concrete type, use `local.observe(&heap).erase()`. Recover it with
`identity.downcast::<T>(&heap)`. The heap checks the issuing epoch before
reading the header and matching the registered Rust type. An expired
observation stays expired even if another object of the same type occupies
the same address. Keep a traced root across safepoints.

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

Use `local.read` to project owned data from a borrowed body.
For a variable-sized result, use the allocator's initializer
to fill the final cell. BigInt operators first try an allocation that cannot
collect. On refusal, they root the operands before the collecting attempt
and read them again in the initializer. The kernel runs once on success,
never on refusal. No writable digit slice escapes the initializer.

Fallible allocation rejects a header, body and aligned tail that together
exceed the 32-bit cell size with `OutOfMemory::AllocationTooLarge`.
For in-object slots, `try_alloc_inline_storage_no_collect` accepts one slab
plan for sizing and initialization. On refusal it returns the original body
without running the initializer. Group placement requires a valid, previously sized carve.

## Typed word storage

A `WordPayload` selects initialized integers or shared cells for reading.
Ordinary object slots and property overflow slabs use a sequential writer.
The writer checks that it consumed every reserved word before publication.
A partial write unwinds through the unpublished cell owner.

Dense arrays use a mutable `u64` slice. The allocator clears the entire
reservation, including large arrays, before lending the slice. In-place
growth clears only the additional bytes before moving the hole bitmap.
Both native backends initialize spare capacity before publishing the
allocation cursor. The bitmap determines which numeric slots are holes.
Only the live tagged prefix can contain traced edges.

A marker reads the layout under its lock and checks the tagged prefix
against the physical extent. String cells keep both nullable children
in the fixed Rust body. Sequential strings have two null fields, ropes
have two children and slices have a parent followed by a null field.
The scalar suffix contains Latin-1 bytes, UTF-16 units or one 32-bit
slice index. Ropes reserve the index word so flattening can replace both
children and reset the index under the layout lock. The marker reads only
the fixed handles. Generated code initializes these fields before publishing
a cell and reads the slice index at its own measured offset.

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
fills. Each worker also owns its promotion buffer. Refilling the buffer or
promoting a large allocation takes the old-space lock.

The same registered Rust type selects evacuation, tracing and destruction.
The collector checks the fixed prefix against the published extent before
claiming a source. Only the winner takes the fixed owner out of its slot.
The header stays shared while other workers wait for forwarding. The suffix
moves in 64-bit words, or 32-bit words for a prefix ending halfway through
a word. Spare bits and padding remain opaque. No worker invokes payload
methods during transfer. The source retains only its forwarding header
after publication. The destination owns any eventual destructor.

At a nursery limit, survivor credit normally discounts one eighth of
the processed bytes. When copied promotions rise from one eighth to one
quarter of the traffic, that discount decreases linearly to zero. Large
objects promoted in place do not qualify for the reduction.

After a major collection, the fraction of old bytes that survived scales
the extra growth above one live-set turnover and the nursery allowance.
The minimum growth step and the separate worst-case promotion reservation
still apply.

A helper can finish a copied ordinary object by reading its atomic snapshot
when it has no external property slab and no young children. A young edge
or a declined snapshot sends the original copy ticket to the collector
before any slot is rewritten. Verification always walks the physical slots.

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

The VM stores the null-prototype shape as a typed handle. A Rust-owned
`RootPage` outside the cage holds 257 four-byte string handles. Slots 0
through 255 name the corresponding Latin-1 units and slot 256 names the
empty string. Full marking visits the page. The VM skips nursery forwarding
for this page because every body is allocated or restored in old space.
Generated code loads an offset from the completed page and combines it
with the cage prefix. For indexed reads on AArch64 the validated string
receiver already carries that prefix.

Snapshot capture walks a separate copy in fixed order, including vacant
slots. Restore checks the type and spelling of each unit and the empty
sentinel before publishing the new page. No page address enters the image.

An error object's sidecar owns its captured stack through a four-byte
`PageKey`. The Rust page stores the frame count and up to 64 bytes of
encoded names, positions and source text in each slot. Longer streams
spill into a contiguous buffer. The isolate keeps one weak key for the last
capture. Consecutive captures with identical frame counts and bytes share
the live record and its single heap charge. A miss reserves the new record
and any spill before replacing the key. Replacement and collection release
one owner each. The last release retires the generation and drops the charge.
Each rendered JavaScript string remains a separate traced edge.

Snapshots store the frame count and encoded bytes with the sidecar's image
offset. Restore reserves the storage without collecting while the root
set is incomplete and acquires a local key in the destination isolate.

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

For repeated flat JSON rows, the parser owns a bounded page containing an
unpublished `ObjectBody`, its fields and the pending `JsStringBody` values.
String tails borrow the input. This page lives only during noncollecting
validation and placement. A failed reservation drops the page before the
general builder takes over. On success, equal-stride strings move into a
nursery run keyed by field index, then the object moves into the same
reservation. Published cells still use the cage layout.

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
