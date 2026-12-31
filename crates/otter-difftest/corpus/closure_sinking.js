// The branch first materializes an arrow with live context, this and
// new.target. A change in the helper's property shape can deopt beforehand.
function weight(entry) {
  return entry.weight + 1;
}

class Summation {
  constructor(seed, entries) {
    this.seed = seed;
    this.total = 0;
    this.matched = "";
    for (let index = 0; index < entries.length; ++index) {
      const capture = { index, seed };
      const take = () => this.seed + ":" + capture.index + ":" +
        capture.seed + ":" + (new.target === Summation);
      const step = weight(entries[index]);
      if (step === 6) {
        this.matched += take() + "/" + take() + ";";
      }
      this.total += step;
    }
  }
}

const normal = Array.from({length: 16}, (_, i) => ({weight: i === 9 ? 5 : 1}));
let total = 0;
let matched;
for (let i = 0; i < 620; ++i) {
  const result = new Summation(i % 11, normal);
  total += result.total;
  matched = result.matched;
}
console.log(total, matched);
const changed = normal.slice();
changed[2] = {get weight() { return 5; }};
changed[14] = {extra: 1, weight: 5};
const result = new Summation(37, changed);
console.log(result.total, result.matched);

function fallbackReader(x) {
  return x * 2;
}

function selectReader(limit, selected, seed) {
  let reader = fallbackReader;
  let sum = 0;
  for (let i = 0; i < limit; ++i) {
    const step = x => x + seed + i;
    if (i === selected) {
      sum = step(sum);
      reader = step;
      break;
    }
    sum += i & 3;
  }
  return reader(sum);
}

let edgeChecksum = 0;
for (let i = 0; i < 650; ++i) {
  edgeChecksum = (edgeChecksum * 31 + selectReader(41, i % 73, i)) | 0;
}
console.log(edgeChecksum, selectReader(43, -1, 9), selectReader(50, 38, 13));
