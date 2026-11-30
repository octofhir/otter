function codeUnits(text) {
  const units = [];
  const length = text.length;
  for (let i = 0; i < length; ++i) units[i] = text.charCodeAt(i);
  return units;
}

const narrow = "abcdefghijklmnopqrstuvwxé";
const wide = narrow + "\u2603\ud800";
let checksum = 0;
for (let i = 0; i < 520; ++i) {
  const text = i & 1 ? narrow : wide;
  const units = codeUnits(text);
  if (units.length !== text.length || units[23] !== 120) throw Error("packed prefix");
  checksum += units[units.length - 1];
}

const rope = narrow.repeat(6) + wide.repeat(9);
const expected = codeUnits(rope);
if (expected[rope.length - 1] !== 0xd800 || codeUnits("").length !== 0) {
  throw Error("wide or empty prefix");
}
// A chunk must consume only its own units and account for the exact tail.
const longNarrow = "0123456789abcdef".repeat(12) + "\xe9";
const longWide = longNarrow.slice(0, 129) + "\ud800\u2603";
for (const text of [longNarrow, longWide, longNarrow.slice(18, 164)]) {
  const units = codeUnits(text);
  if (units.length !== text.length) throw Error("chunk length");
  for (let i = 0; i < units.length; ++i) {
    if (units[i] !== text.charCodeAt(i)) throw Error("chunk content");
  }
}
let intercepted = 0;
Object.defineProperty(Array.prototype, "7", {
  configurable: true,
  set(value) { intercepted += value; }
});
const sparse = codeUnits(narrow);
delete Array.prototype[7];
if (Object.hasOwn(sparse, "7") || sparse.length !== narrow.length ||
    intercepted !== 104 || sparse[8] !== 105) {
  throw Error("indexed prototype setter");
}

const original = String.prototype.charCodeAt;
let calls = 0;
String.prototype.charCodeAt = function (index) {
  ++calls;
  return -index;
};
const mapped = codeUnits("test");
String.prototype.charCodeAt = original;
if (calls !== 4 || mapped.length !== 4 || !Object.is(mapped[0], -0) || mapped[3] !== -3) {
  throw Error("method replacement");
}
console.log(checksum, expected.length, intercepted, calls);
