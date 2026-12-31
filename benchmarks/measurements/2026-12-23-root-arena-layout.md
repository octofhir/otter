# Root lookup and traversal under sparse occupancy

Keep the dense live list for persistent roots. Direct indexing deserves a
separate experiment on frequently read records with sustained high occupancy.
This probe measures a frozen layout. It makes no prediction about interpreter
throughput or full collection pauses.

## Method

On macOS arm64, rustc 1.100.0-beta.7 (fd8e211ae), compile the
[standalone probe](root_arena_layout.rs) against the implementation at
`7259218a9`. From the repository root run

```sh
rustc --edition 2024 -O -D warnings benchmarks/measurements/root_arena_layout.rs -o /tmp/root-layout
/tmp/root-layout > /tmp/root-layout.csv
```

Fill 262,144 slots with distinct nonzero 32-bit payloads, then retain
every Nth slot. The dense arena repairs reverse links on removal. The
direct model stores a generation and payload at each slot and uses a
side bitmap for enumeration. Generation zero identifies vacant slots
in this snapshot. Both read loops check owner and generation and use
the same deterministic shuffle. Each traversal calls the same out-of-line
checksum function once per live record in storage order.

Discard one warmup round. Rotate the order of the four cases over 16
measured rounds with 32 passes per sample. Every pass checks its sum.
The table gives column medians from the [raw samples](2026-12-23-root-arena-layout.csv)
in nanoseconds per live record.

| Live fraction | Dense lookup | Direct lookup | Dense traversal | Bitmap traversal |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 1.954 | 1.092 | 2.604 | 2.630 |
| 1/8 | 1.661 | 0.955 | 2.569 | 2.661 |
| 1/64 | 1.226 | 0.919 | 2.555 | 2.514 |
| 1/1024 | 1.383 | 1.211 | 2.543 | 7.060 |

## Implications

At full occupancy the direct read saves 0.862 ns. At 1/1024 occupancy
the bitmap traversal costs 4.517 ns more per live record. Direct indexing
still has to visit every bitmap word. The result depends on slot distribution
and cache locality. A clustered live set could behave differently.

The direct model excludes allocation, free-list metadata, reuse, wraparound,
concurrent marking and moving collection. A live index alone cannot distinguish
two occupancies of a reused slot. Any candidate for persistent roots must
reject stale and foreign keys, retire exhausted generations and preserve
weak clearing. A stable index also needs an explicit way to resolve a moved
payload. Neither lookup here includes that extra forwarding cost.
