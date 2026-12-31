# Stable object IDs through evacuation

Keep direct offsets for general interpreter reads. A table of stable IDs
looks worth testing for objects with many incoming references that are
rarely read between collections. This is a layout experiment. It does
not change the runtime or establish the safety of unrooted offsets.

## Method

The [standalone probe](stable_object_ids.rs) uses safe Rust and a lifetime
brand scoped to one arena. A 32-bit ID splits into a 24-bit logical index
and an 8-bit generation. A four-byte table entry carries a physical index
and generation. A lookup checks table bounds and generation before indexing
the array of eight-byte payloads. The direct baseline indexes the same array
with a checked 32-bit position.

Every payload has either one or eight incoming edges. References are shuffled
and all objects survive. Evacuation swaps random disjoint pairs. Both layouts
use the same precomputed forwarding vector. Direct repair updates each edge.
Stable repair updates each table entry once in logical order. Only the index
repair is timed. Building the mapping, tracing, copying bodies, allocating
storage and collecting dead objects are excluded. Outside the timer every
edge must resolve to its original value both after moving and after undoing
the permutation. A deliberately mismatched generation must fail.

On macOS arm64 run

```sh
rustc --edition 2024 -O -D warnings benchmarks/measurements/stable_object_ids.rs -o /tmp/ot-stable-ids
/tmp/ot-stable-ids > /tmp/ot-stable-ids.csv
```

Rotate the four operations each round. Discard one warmup and take medians
over 16 [recorded rounds](2026-12-23-stable-object-ids.csv). Each sample
covers at least 1,048,576 references. All columns are ns per reference,
including table repair amortized across incoming edges.

| Objects | Edges per object | Direct read | ID read | Direct repair | ID repair |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 4,096 | 1 | 0.343 | 0.696 | 0.351 | 0.514 |
| 4,096 | 8 | 0.352 | 0.746 | 0.502 | 0.065 |
| 262,144 | 1 | 0.700 | 1.364 | 0.845 | 0.641 |
| 262,144 | 8 | 0.725 | 1.400 | 0.941 | 0.082 |

## Interpretation

With eight references per object, one repair saves 0.438 or 0.859 ns
per reference. Each read costs an additional 0.395 or 0.675 ns. Two reads
per reference between moves consume the measured repair saving in both
sizes. With one edge per object, even a single read costs more than the
repair saving. Real generational collections can skip most old references.

The model assumes dense occupancy. It omits free lists, weak clearing,
concurrency, generation exhaustion and the cost of maintaining an inverse
index when a collector discovers a moved object by physical address.
Before using a packed ID in a live arena, retire slots on generation
exhaustion and enforce owner separation wherever IDs cross type-erased
boundaries. The [root occupancy measurements](2026-12-23-root-arena-layout.md)
cover separate costs for sparse traversal.
