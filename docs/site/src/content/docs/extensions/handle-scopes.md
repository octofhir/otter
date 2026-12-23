---
title: "Handle Scopes: Building JS Values"
---

Use `NativeCtx::scope` when building values in a builtin, Web API or
native module. Any allocation may move a young object. A raw `Value`,
`JsObject` or `JsString` still holds its old offset after that move.

A `Local` points into an arena that the collector updates in place.
It borrows the scope that created it. Rust rejects attempts to use the
handle after the scope ends.

## The API in one example

```rust
use otter_vm::{NativeCtx, NativeError, Value};

fn build_config(ctx: &mut NativeCtx<'_>, port: u16) -> Result<Value, NativeError> {
    ctx.scope(|mut scope| {
        let obj = scope.object()?;                       // %Object.prototype%
        let href = scope.string("http://localhost/")?;
        scope.set(obj, "href", href)?;
        let port_value = scope.number(f64::from(port));
        scope.set(obj, "port", port_value)?;

        let items = scope.array(2)?;
        let first = scope.string("a")?;
        scope.set_index(items, 0, first)?;
        scope.set(obj, "items", items)?;

        Ok(scope.finish(obj))                                    // hand off to the VM
    })
}
```

Every local minted through `scope` is rooted for the whole closure. Allocate in
any order, let collections fire wherever they like — every handle keeps
resolving to the current location of its object.

## Build records in a loop

Prepare a layout once for each ordered key list. Keep the layout in the
interpreter that issued it. Each row can use a short child scope, while
the result array stays rooted in the parent.

```rust
use otter_vm::{NativeCtx, NativeError, Value};

fn rows(ctx: &mut NativeCtx<'_>, names: &[String]) -> Result<Value, NativeError> {
    ctx.scope(|mut scope| {
        let layout = scope.object_layout(&["name"])?;
        let out = scope.array(names.len())?;
        for (index, name) in names.iter().enumerate() {
            scope.scope(|mut row| {
                let name = row.string(name)?;
                let object = row.object_with_layout(layout, &[name])?;
                row.set_index(out, index, object)
            })?;
        }
        Ok(scope.finish(out))
    })
}
```

Use `object_with_layout` when all values are ready. For incremental
construction, `object_of_layout` initializes every field to `undefined`.
Use `set_slot` and `slot` only on the expected layout. They reject out-of-range
indices, dictionary objects and accessor fields. Writes require writable data.
Use named access for arbitrary objects. Keep all locals in their issuing
interpreter, including when calling a second runtime from a callback.

### Keep a partial result across child scopes

A streaming parser sometimes finishes fields out of order. Wrap the parse in
`with_pending_values` and park each unfinished field before leaving its
child scope. Retrieve the field in a later scope and release it once a
traced object owns it.

```rust
scope.with_pending_values(|scope, pending| {
    let token = scope.scope(|mut child| {
        let value = child.string("parsed")?;
        child.pending_value(pending, value)
    })?;
    let value = scope.local_pending_value(pending, token)
        .expect("live token from this operation");
    scope.set(result, "field", value)?;
    scope.release_pending_value(pending, token);
    Ok::<(), NativeError>(())
})?;
```

A token from another operation, or one already released, resolves to
`None`. Leaving the operation drops its remaining roots, including on
error or panic. For callbacks retained beyond the native call, use a
persistent root and release it when the host resource closes.

## Consume an iterable one item at a time

Use `try_for_each` in a native call with an active JS execution context.
This example records the last index of each distinct value. The map
survives the entire loop. Each item and its index occupy a child scope
that closes before the next iterator step.

```rust
use otter_vm::{NativeCtx, NativeError, Value};

fn last_indices(ctx: &mut NativeCtx<'_>, input: Value) -> Result<Value, NativeError> {
    ctx.scope(|mut scope| {
        let input = scope.value(input);
        let out = scope.map_collection()?;
        scope.try_for_each(input, "lastIndices", |step, item, index| {
            let position = step.number(index as f64);
            step.map_set(out, item, position)
        })?;
        Ok(scope.finish(out))
    })
}
```

The callback can call JS or allocate. A catchable callback error closes
the iterator while preserving the original throw. If `next()` itself
fails, that error propagates directly. For lookups, `map_get(map, key)`
returns `None` for a missing key and `Some(local)` for a stored value,
including JavaScript `undefined`.

## Method reference

Creation methods on `NativeScope` park each result and return `Local<'scope>`:

| Method | Produces |
|---|---|
| `string(&str)` | JS string |
| `object()` / `bare_object()` | ordinary object with the default or null prototype |
| `object_with_prototype(local)` | object with a rooted explicit prototype |
| `array(len)` | array of `len` holes |
| `host_object(data)` | host-backed object |
| `number(f64)` / `boolean` / `undefined` / `null` | immediates |
| `value(value)` | parks an incoming raw `Value` before allocation |

Access resolves locals through their current arena slots:

| Method | Does |
|---|---|
| `get(obj, key)` | property read returning a new local |
| `global_binding(name)` | ordinary global identifier read, including script lexical bindings, TDZ and unresolvable-name errors |
| `global_binding_typeof(name)` | observable `typeof` global read, suppressing only unresolvable names |
| `typeof_kind(local)` | canonical nonallocating ECMAScript `typeof` classification |
| `set(obj, key, value)` | ordinary property assignment |
| `define(obj, key, value, flags)` | defines explicit data attributes |
| `set_index(array, index, value)` | array element write |
| `string_value(local)` | returns an owned Rust string |
| `object_allocation_bytes(local)` | reads the actual ordinary cell footprint |
| `finish(local)` | synchronous value handoff, valid until the next allocation |

`object_allocation_bytes` includes the GC header and inline field region. It
excludes separate slabs, exotic state and external storage; it is not a retained
heap estimate. The query performs no JS allocation or reentry and returns only
an owned scalar.

`global_binding` follows the active realm's global environment: script lexical
bindings precede the global object record; TDZ and unresolvable names throw.
`global_binding_typeof` applies the special `typeof` rule only to unresolvable
names. Object-record getters run normally. `global(name)` is
the existing nonobservable bootstrap probe; use `global_binding` when replacing
an observable identifier read. Keep repeated reads separate when getters can
replace the receiver or callable between a guard and the call.

A top-level engine host extent may consume its `NativeError` through
`NativeCtx::take_native_error` into the existing owned `RunError`, then use the
runtime's canonical diagnostic mapping. The conversion delegates the VM's one
native-error projection and transfers actual pending source frames and detail.
An already-thrown JS value retains its pending root; a bare native error class
uses the canonical intrinsic materializer. This boundary does not give nested
contributors permission to clear an enclosing call's pending error state.

Interpreter-internal code (inside `otter-vm`) uses the same core via
`Interpreter::with_handle_scope` + the `scoped_*` methods on `Interpreter`.

## The rules

1. **Never hold a raw `Value`/`JsObject`/`JsString` across an allocating
   call.** If you receive one (an argument, a property read), park it with
   `scope.value` before your first allocation and use the handle from then
   on.
2. **`finish` is a hand-off, not a loophole.** The raw `Value` it returns is
   valid only until the next allocation. Return it to the VM immediately or
   store it into an already-rooted object. Never stash it in a local and keep
   allocating.
3. **Don't re-derive raw values inside the scope.** Resolve through the
   handle every time (`scope.get`, `scope.string_value`, …). The whole point is
   that the arena slot is the single source of truth.
4. **Flags must match the surface you're building.** `scope.set` performs
   ordinary assignment; spec'd attributes go through
   `scope.define` with explicit `Attr::…().to_flags()` — copy the
   attribute choices from the code you're replacing or the spec text.
5. **Scopes nest freely.** Open an inner scope for per-iteration temporaries
   in a loop; its handles die at the inner boundary, the outer ones survive.
   Keeps the arena small in long loops.

## What NOT to write

```rust
// BROKEN: every later alloc can move the earlier strings.
let href = string_value(ctx, &href_text)?;
let proto = string_value(ctx, &proto_text)?;    // href may be stale now
let obj = ObjectBuilder::from_host_data(ctx, state)?;  // both may be stale now
```

A `Vec<Value>` is not a root. For example, the next call to an iterator
may move an object returned by the previous call. Keep each result in a
`Local` until a traced array owns it. If the operation only consumes each
item once, prefer `NativeScope::try_for_each`.

The array allocator traces its input slice only during allocation. Keep
unrelated values in a scope, not in auxiliary lists of root slots. Read
the handle again after any operation that can collect.

## Testing your native

Every native that builds multiple values must hold up under GC stress:

```bash
cargo build --release -p otter-cli
for s in {1..16}; do
  OTTER_GC_STRESS=$s target/release/otter -p '<exercise your surface>'
done
# outputs must be identical for every stride, and identical to stride-0
OTTER_GC_VERIFY=1 OTTER_GC_STRESS=8 target/release/otter -p '...'   # no "corrupt slot" lines
```

`OTTER_GC_STRESS=N` forces a scavenge every N allocations, which helps expose
stale handles. A passing stress run does not prove that every slot is safe.

## Escape-proofing is compiler-enforced

`Local<'scope>` borrows the scope token; letting a handle outlive its scope is
a compile error:

```rust
let leaked = ctx.scope(|mut scope| scope.string("x").unwrap());
// The returned handle would outlive its scope.
```

## Codebase invariant

Choose storage by lifetime. Lexical locals use a contiguous `HandleArena`
range that closes as a unit. Pending and persistent roots can be released
in any order, so they use `RootArena` keys that check both the issuing
arena and the slot generation. Neither kind of handle pins the object.

The collector marks these arenas, timers, pending imports, queued jobs
and cold frame records by reading edges. During a move the same walk updates each owning cell. A weak
persistent entry keeps a typed `JsWeakRef` cell alive, not its target.
Resolving the entry after the last strong reference disappears can return
`None` even while the entry's key is still valid.

`ValueWindow` reads arguments and captures by value. Use `scope.argument(args, index)`
to keep a rooted argument across allocation. For a single immediate read,
`args.argument(index)` returns `undefined` when absent; `args.get(index)`
distinguishes absence from an explicit `undefined`. Iterators read each slot
on demand. A value already returned by an iterator is not a root.
A window built from an immutable Rust slice does not register its elements.

For the receiver and constructor target, use `scope.this()` and
`scope.new_target()`. The lower-level `ctx.this_value()` and `ctx.new_target()`
lend read-only metadata slots. Their `get()` method reads a copy without
exposing a reference into mutable storage. The slot borrow must end before
allocating or reentering through the context.

The host trampoline borrows the incoming argument cells for one call.
An empty argument list has no backing storage requirement. For `call`,
`apply` and proxy forwarding, read the receiver again after a getter or
other operation that can move it.

An interpreter frame is different: the trampoline keeps its address stable,
not the addresses of objects in its registers. `DispatchFrame` lends the
frame or the stack for a short borrow. End register borrows before calling
back into JavaScript. After a collecting operation, reload live values
from their handles or registers, even on an error path.

During bootstrap, `BuiltinSpec::install` uses typed handles while it builds
the constructor and prototype. `ObjectBuilder` roots the receiver across
allocating operations, and `NamespaceBuilder` delegates to it. Native method
bodies use `ctx.scope`; they do not supply lists of root addresses.
