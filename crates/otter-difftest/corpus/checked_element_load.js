function addOne(array, key) {
  const value = array[key | 0];
  return value + 1;
}

const sources = [
  [3, 11, 18],
  ["keep", 11, 19],
  new Uint8Array([1, 11, 21]),
  new Int8Array([2, 11, -12])
];
let sum = 0;
for (let i = 0; i < 2400; ++i) sum += addOne(sources[i & 3], 1);
if (sum !== 28800 || addOne(sources[3], 2) !== -11) throw Error("own exact results");
if (addOne([0, -0, 1], 1) !== 1 || addOne([4, 0.5], 1) !== 1.5 ||
    addOne([4, 2147483648], 1) !== 2147483649 || addOne(["x"], 0) !== "x1") {
  throw Error("non-Int32 values preserve the complete source operation");
}

let calls = 0;
const receiver = new Proxy([], {
  get(_array, key) {
    ++calls;
    if (key === "-1") return 6;
    throw 71;
  }
});
if (addOne(receiver, -1) !== 7) throw Error("negative property key");
try {
  addOne(receiver, 18);
  throw Error("expected abrupt get");
} catch (error) {
  if (error !== 71) throw error;
}
if (calls !== 2) throw Error("proxy get executes exactly once");
console.log(sum, calls);

function addPresent(table) {
  return table[1] + 1;
}

const tagged = [null, 11];
for (let i = 0; i < 1500; ++i) {
  if (addPresent(tagged) !== 12) throw Error("checked tagged slot");
}
tagged[1] = 0.5;
if (addPresent(tagged) !== 1.5) throw Error("checked slot with fractional number");
tagged[1] = -0;
if (addPresent(tagged) !== 1) throw Error("checked slot with negative zero");
delete tagged[1];
let reads = 0;
Object.defineProperty(Array.prototype, "1", { configurable: true, get() {
  reads++;
  return 41;
}});
const inherited = addPresent(tagged);
delete Array.prototype[1];
if (inherited !== 42 || reads !== 1) throw Error("checked slot's inherited lookup");
