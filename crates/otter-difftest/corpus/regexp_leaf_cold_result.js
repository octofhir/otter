// The original exec returns an Array or null on both the nursery hit and
// the collecting path. Coercion can collect and change later property reads.
const re = /(x)(y)?/;
let coerced = 0;

function measure(receiver, input, kept, mutate) {
  const match = receiver.exec(input);
  if (!match) return kept.value - 1;
  if (mutate) mutate(match);
  return match.length + kept.value;
}

function useReceiverAsInput(receiver) {
  return !!receiver.exec(receiver);
}

let sum = 0;
for (let i = 0; i < 384; ++i) {
  sum += measure(re, i & 1 ? "xy" : "z", { value: i & 3 });
  if (!useReceiverAsInput(re)) throw Error("aliased operands");
}
if (sum !== 960) throw Error("initial checksum " + sum);

const input = {
  toString() {
    ++coerced;
    if (typeof gc === "function") gc();
    return "xy";
  },
};
if (measure(re, input, { value: 12 }) !== 15 || coerced !== 1) {
  throw Error("collecting miss lost or reevaluated its operands");
}
if (measure(re, input, { value: 4 }, match => { match.length = 0x80000000; }) !== 0x80000004 ||
    coerced !== 2) {
  throw Error("array proof skipped length range or replayed coercion");
}

re.exec = () => ({ length: 23 });
if (measure(re, "xy", { value: 4 }) !== 27) throw Error("replaced method identity");
console.log("ok:regexp-leaf-cold-result", sum, coerced);
