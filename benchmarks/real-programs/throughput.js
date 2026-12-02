// Each iteration processes the same input. Fingerprint the final result
// after stopping the clock and report validation time separately.
const run = workloads[benchSpec.id](benchLib, benchInput);
let result;
for (let i = 0; i < benchSpec.warmup; i++) result = run(i);
const start = performance.now();
for (let i = 0; i < benchSpec.count; i++) result = run(i + benchSpec.warmup);
const done = performance.now();
const hash = fingerprint(result);
benchLog("BENCH " + JSON.stringify({
  hashes: [hash], count: benchSpec.count,
  workMs: done - start, validationMs: performance.now() - done,
}));
