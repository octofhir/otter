# Scoped roots and interpreter dispatch

macOS arm64, release, stress and verification disabled. The three columns
within each series follow the same order.

- E is the saved interpreter baseline at `373cf48f5`, before lazy reentry changes.
- I is the direct staging implementation at `628b1eac5` with an unused
  argument count accessor still present in the build.
- J adds heap publication of the local handle buffer and removes that accessor.

Each case runs once per process with `otter --interpreter --timeout 0 -p`.
After one discarded run per binary, all six permutations of E, I and J run
once. Every completion must match. Instructions are process totals from
`/usr/bin/time -l` in millions. Kernel times use `performance.now()` around
one `engineKernel()` call after script setup. Each cell reports medians.
Deltas compare J with E. With six observations timing differences are
indicative only. The measurements isolate neither GC pauses nor JIT cost.

| Workload | Instructions M (E → I → J) | Change | Kernel ms (E → I → J) | Change |
| --- | ---: | ---: | ---: | ---: |
| method-call-monomorphic | 2847.46 → 2644.62 → 2646.71 | -7.05% | 195.92 → 175.98 → 173.98 | -11.20% |
| spread-call-family | 3658.62 → 3626.98 → 3653.18 | -0.15% | 242.75 → 238.05 → 238.44 | -1.78% |
| property-polymorphic | 2773.37 → 2721.13 → 2831.89 | +2.11% | 180.07 → 176.36 → 182.59 | +1.40% |
| shape-branches | 154.35 → 156.69 → 157.66 | +2.14% | 13.16 → 13.32 → 11.67 | -11.32% |
| bigint-results | 244.30 → 243.70 → 250.33 | +2.47% | 13.73 → 15.07 → 14.27 | +3.93% |
| string-concat | 947.56 → 954.47 → 976.73 | +3.08% | 65.25 → 67.14 → 68.76 | +5.39% |
| json-callbacks | 425.10 → 433.36 → 447.04 | +5.16% | 28.14 → 28.71 → 29.59 | +5.15% |
| assign-keys | 744.97 → 737.97 → 764.54 | +2.63% | 48.88 → 48.22 → 50.77 | +3.88% |

## Interpretation

The method workload retained its instruction reduction. Spread was close
to baseline. Six workloads retired more instructions than E. All eight
retired more instructions in J than in I. Property access went from 1.88%
below E to 2.11% above. JSON callbacks had the largest net increase.
The I-to-J comparison includes the ownership change and compiler effects.
It does not isolate the cost of individual buffer borrows. The next
measurement should separate per-access checks from allocation and tracing
with a fixed number of live locals. The full-pause tail in
[typed edges](2026-12-23-typed-edges.md) remains unverified here.

The first six inputs are the matching files in [scripts](../scripts).
The additional workloads run separately.

```js
const data = {items: [{n: 7}, {n: 8}], x: 3};
function replace(k, v) { return k === "n" ? v + 1 : v; }
function engineKernel() {
  let sum = 0;
  for (let i = 0; i < 10000; i++) sum += JSON.stringify(data, replace).length;
  return sum;
}
```

```js
let source = {a:1,b:2,c:3,d:4,e:5,f:6,g:7,h:8,i:9,j:10};
function engineKernel() {
  let sum = 0;
  for (let i = 0; i < 15000; i++) sum += Object.assign({}, source).j;
  return sum;
}
```
