---
title: "Arguments objects and activation reads"
---

Each activation keeps its original actual arguments separately from its
formal parameters. Extra arguments remain available. Assigning to a missing
formal does not create an indexed property. The interpreter and generated
code expose the same live argument window to the VM.

## Local reads

After AST lowering, the compiler follows the implicit `arguments` binding
through register and local copies, including joins and exception edges. It
can remove object creation when all uses are copies, length reads or indexed
reads. The compiler removes creation and the entire chain of proven identity
copies before bytecode publication. Branches, handler ranges, source positions
and pending closure operands use the resulting instruction layout. A captured
alias, a merge with an ordinary value, direct eval or suspension keeps the
ordinary object.

| Operation | Source before materialization |
| --- | --- |
| `LoadArgumentsLength` | Number of actual arguments at entry |
| `LoadArgumentsElement` | Incoming value at a present index |
| `LoadMappedArgument` | Live parameter slot for a present mapped index, incoming value for an extra or unmapped index |

In a sloppy function with simple parameters, only the last occurrence of
a repeated parameter name can alias an index. The compiler records those
indices in ascending order. The verifier checks that every mapped scalar
read names the same parameter context as the binding table. The context is
an explicit bytecode operand so it stays live across calls and deoptimization.
A closure can update a formal without capturing the arguments object.

Even a read can expose an alias. For example, a function called with one
argument might evaluate `arguments[8]`. An inherited getter for property
`"8"` can write `this[0]`, which must update the first formal.

The interpreter checks the actual count before reading a parameter slot.
Template uses the VM's scalar operation for mapped indices. Graph can
forward a known slot value for a constant index or select among a bounded
set of live bindings for a dynamic index. A spliced function uses its own
call operands and count. An unproven context or an oversized selection
keeps the ordinary operation.

## Observable materialization

Non-index keys and out-of-range indices materialize the arguments object
before ordinary property access. This preserves key coercion, inherited
getters, exceptions and symbol properties. Once a getter exposes or mutates
its receiver, subsequent reads in the activation use that same object,
including changes to length, descriptors and deleted mappings.

The native frame owns a nullable compressed object root. Generated entries
initialize it before publication and the collector rewrites it in place.
The runtime roots property keys before materialization can allocate.
Generated probes retain no raw window address across reentry or a backedge.

An arguments object receives the realm's original `%Array.prototype.values%`
as its iterator method. Replacing `Array.prototype.values` does not affect
creation. The snapshot root walk traces the original callable.

## Inlining and forwarding

Graph can keep a strict, unmapped arguments object virtual when an inlined
consumer reads only its length. An eager exit restores one object from the
physical activation for all aliases, including references in inlined frames.

The compiler uses `CallForwardArguments` for proven apply-only uses. Graph
also recognizes the original `Reflect.apply` and `Function.prototype.apply`
by their loaded callable identity. When an untouched strict object or rest
array serves only as the list, the call can forward the actual window and
skip the leading formals for rest. A failed identity check resumes with the
evaluated callable and operands. The list is restored as the original kind
of object. An observable list uses ordinary array-like property access.
