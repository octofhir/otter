// Earlier conversions must survive later BigInt allocations and view construction.
const inputs = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"];
const signed = new BigInt64Array(inputs);
const unsigned = new BigUint64Array(signed);
const copy = unsigned.slice(1, 9);
for (let i = 0; i < copy.length; ++i) {
  if (copy[i] !== BigInt(i + 2)) throw Error("wrong element");
}
const words = inputs.join("::");
const parts = words.split("::");
const matches = words.split(/::/);
const units = "abc\ud800xyz".split("", 5);
if (parts.join("::") !== words || matches.join("::") !== words ||
    units[3].charCodeAt(0) !== 0xd800 || units.length !== 5) throw Error("wrong split");
console.log(parts.length, copy.length, String(copy[7]), units[4]);
