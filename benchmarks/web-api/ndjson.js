// Each line is a batch of observations from the Seattle weather export.
const lines = weatherFeed.split("\n");
function summarizeWeather() {
  const months = new Map();
  for (const line of lines) {
    for (const row of JSON.parse(line)) {
      const month = row.date.slice(0, 7);
      const total = months.get(month) ?? [0, 0, 0];
      total[0]++;
      total[1] += Math.round(10 * row.precipitation);
      total[2] += Math.round(10 * row.temp_max);
      months.set(month, total);
    }
  }
  return Array.from(months);
}
const measurements = [];
const hashes = [];
for (let i = 0; i < count + warmup; i++) {
  const start = performance.now();
  const result = summarizeWeather();
  if (i >= warmup) measurements.push(performance.now() - start);
  const text = JSON.stringify(result);
  let hash = 2166136261;
  for (let j = 0; j < text.length; j++) hash = Math.imul(hash ^ text.charCodeAt(j), 16777619);
  hashes.push(text.length + ":" + (hash >>> 0).toString(16));
}
(typeof print === "function" ? print : console.log)("BENCH " + JSON.stringify({
  hashes, workMs: measurements.reduce((a, b) => a + b, 0), count
}));
