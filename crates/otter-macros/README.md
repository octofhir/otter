# otter-macros

## Expose Rust code to JavaScript

For a new extension, start with the [working template](../../examples/extension-template/src/lib.rs).
The template depends on `otter-runtime` and `otter-macros`. Its tests exercise
the generated bindings from JavaScript.

| To expose | Use | Example in the template |
| --- | --- | --- |
| A Rust type with methods | `#[derive(HostClass)]` and `#[js_class]` | `Counter` |
| A global namespace | `#[js_namespace]` | `Acme` |
| A hosted module | `#[js_module]` | `acme:util` |
| A set of globals | `romp!` | `ACME_EXTENSION` |

Register the globals with `Runtime::builder().extension(&ACME_EXTENSION)`
and the module with `.hosted_module(UTIL_HOSTED_MODULE)` before calling
`.build()`. The macros generate the conversion and registration code.
Use `cargo doc -p otter-macros --open` for the full attribute reference.

## Engine macros

| Role                                     | Macro              | Mnemonic                         |
|------------------------------------------|--------------------|----------------------------------|
| Namespace intrinsic (non-constructible)  | `holt!`            | a den holding methods + constants |
| Class intrinsic (callable ctor + proto)  | `couch!`           | a couch of otters — ctor + instances |
| Grouped method-spec table                | `raft!`            | a raft of methods floating together |
| Single binding (annotates one Rust fn)   | `#[dive]`          | one focused act                  |
| Host-owned object surface                | `burrow!`          | a private stash the embedder owns |
| Hosted module loader (`otter:kv`, …)     | `lodge!`           | the module home                  |
| `SafeTraceable` derive (GC body fields)  | `#[derive(Pelt)]`  | the coat that keeps roots alive  |
| `SafeFinalize` derive (drop-time cleanup)    | `#[derive(Groom)]` | the cleanup ritual               |

Exported JavaScript names and arity are always explicit in the macro metadata —
the macro never infers them from Rust identifiers.

## Build objects inside native methods

A hand-written VM native reads arguments through a `ValueWindow`. Each
allocation can move a young object. Hold a `Local` for each value you need
after another allocation. Finish the scope with the value to return.

```rust
use otter_vm::{NativeCtx, NativeError, Value, ValueWindow};

fn describe(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    ctx.scope(|mut scope| {
        let obj = scope.object()?;
        let href = scope.string("http://localhost/")?;
        scope.set(obj, "href", href)?;
        let port = scope.number(80.0);
        scope.set(obj, "port", port)?;
        Ok(scope.finish(obj))
    })
}
```

Read the [handle scope guide](../../docs/site/src/content/docs/extensions/handle-scopes.md)
for nested scopes, temporary roots and stress testing.
