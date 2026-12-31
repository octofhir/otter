const initialized = performance.now();
const run = workloads[benchSpec.id](typeof benchLib === "undefined" ? undefined : benchLib, benchInput);
const prepared = performance.now();
const hashes = [];
let workMs = 0, validationMs = 0;
for (let i = 0; i < benchSpec.warmup + benchSpec.count; i++) {
  const start = performance.now();
  const result = run(i);
  const done = performance.now();
  hashes.push(fingerprint(result));
  const verified = performance.now();
  if (i >= benchSpec.warmup) {
    workMs += done - start;
    validationMs += verified - done;
  }
}
benchLog("BENCH " + JSON.stringify({
  hashes, libraryMs: initialized - benchStart, setupMs: prepared - initialized,
  workMs, validationMs, count: benchSpec.count,
}));
