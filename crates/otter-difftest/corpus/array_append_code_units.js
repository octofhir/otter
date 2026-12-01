// Counted native push and indexed stores retain code units, the exact
// source loop limit, and the receiver's prefix when a slab grows.
function pushUnits(array, source, from, to) {
  for (let i = from; i < to; i++) array.push(source.charCodeAt(i));
  return array;
}

function copyUnits(source) {
  var array = [];
  for (var i = 0, end = source.length; i < end; i++) array[i] = source.charCodeAt(i);
  return array;
}

function privateNumbers(source) {
  const array = [];
  for (let i = 0, end = source.length; i < end; i++) array[i] = source[i] ^ 65535;
  return array;
}

function check(array, prefix, source, from, to) {
  if (array.length !== prefix + to - from) throw Error("length");
  let sum = 0;
  for (let i = from; i < to; i++) {
    const unit = array[prefix + i - from];
    if (unit !== source.charCodeAt(i)) throw Error("code unit at " + i);
    sum = (sum + unit) | 0;
  }
  return sum;
}

const latin = "AZ\0ÿ4".repeat(37);
const wide = "\u0100\ud800\udfff中\0".repeat(41);
const mixed = latin.repeat(9) + wide.repeat(12);
const sliced = mixed.slice(218, 1877);
const numbers = [1, 2, 3, 4, 5, 6, 7, 8];
for (let i = 0; i < 650; i++) {
  if (copyUnits("Z")[0] !== 90) throw Error("short indexed write");
}
let checksum = 0;
for (let i = 0; i < 160; i++) {
  const source = i & 1 ? latin : wide;
  const start = i % 9;
  const end = source.length - i % 29;
  checksum += check(pushUnits([], source, start, end), 0, source, start, end);
  checksum += check(copyUnits(source), 0, source, 0, source.length);
  const result = privateNumbers(numbers);
  if (result.length !== numbers.length || result[0] !== 65534 || result[7] !== 65527)
    throw Error("private numeric seed");
  delete result[1];
  if (Object.hasOwn(result, "1") || result[2] !== 65532) throw Error("seed bitmap");
  result[1] = 42;
  if (result[1] !== 42) throw Error("restore hole");
}

for (const source of [latin, wide, mixed, sliced]) {
  const prefixes = [[3, 4], [0.125], ["sentinel"], [10, , 20], [3.5, , 4.5]];
  for (const out of prefixes) {
    const prefix = out.length;
    const snapshot = out.slice();
    checksum += check(pushUnits(out, source, 3, source.length - 7), prefix,
                      source, 3, source.length - 7);
    for (let i = 0; i < prefix; i++) {
      if (out[i] !== snapshot[i] || Object.hasOwn(out, i) !== Object.hasOwn(snapshot, i))
        throw Error("changed prefix");
    }
  }
  checksum += check(copyUnits(source), 0, source, 0, source.length);
}

for (const length of [1, 63, 64, 65, 511, 512, 513]) {
  const input = [];
  for (let i = 0; i < length; i++) input.push(i);
  const result = privateNumbers(input);
  if (result.length !== length) throw Error("numeric capacity");
  for (let i = 0; i < length; i++) {
    if (result[i] !== (i ^ 65535)) throw Error("numeric slot " + i);
  }
  delete result[length - 1];
  if (Object.hasOwn(result, length - 1)) throw Error("numeric bitmap tail");
  result[length - 1] = 37;
  if (result[length - 1] !== 37) throw Error("numeric bitmap restore");
}

const kept = [];
for (let i = 0; i < 17; i++) kept.push(pushUnits([], mixed, i, mixed.length - i));
if (typeof gc === "function") gc();
for (let i = 0; i < kept.length; i++)
  checksum += check(kept[i], 0, mixed, i, mixed.length - i);

const overridden = [];
let hits = 0;
overridden.push = function(value) {
  hits++;
  return Array.prototype.push.call(this, value + 1);
};
pushUnits(overridden, latin, 1, 11);
if (hits !== 10 || overridden[0] !== latin.charCodeAt(1) + 1) throw Error("changed push");
const fixed = [];
Object.defineProperty(fixed, "length", { writable: false });
try { pushUnits(fixed, latin, 0, 3); throw Error("missing push error"); }
catch (err) { if (!(err instanceof TypeError) || fixed.length !== 0) throw err; }
const inherited = [];
let inheritedValue = -1;
Object.setPrototypeOf(inherited, Object.create(Array.prototype, {
  0: { set(value) { inheritedValue = value; } }
}));
pushUnits(inherited, latin, 1, 3);
if (inheritedValue !== latin.charCodeAt(1) || Object.hasOwn(inherited, 0) ||
    inherited.length !== 2 || inherited[1] !== latin.charCodeAt(2))
  throw Error("inherited setter");
const beyond = pushUnits([], "Ab", 1, 4);
if (beyond[0] !== 98 || !Number.isNaN(beyond[1]) || !Number.isNaN(beyond[2]))
  throw Error("bounds");

console.log("array unit spans:" + checksum);
