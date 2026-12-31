"use strict";
function makeArray(n) { return new Array(n); }
for (let i = 0; i < 2600; i++) {
  const a = makeArray(8 + (i & 7));
  if (a.length !== 8 + (i & 7) || Object.hasOwn(a, 7)) throw Error("length");
}
function buildIndexed(n) {
  const a = new Array(n);
  for (let i = 0; i < n; i++) a[i] = 0;
  return a;
}
buildIndexed(16900);
const initialized = buildIndexed(16900);
if (initialized.length !== 16900 || initialized[16899] !== 0 || Object.hasOwn(initialized, 16900)) {
  throw Error("indexed prefix growth changed logical length");
}
const large = makeArray(2147483650);
if (large.length !== 2147483650 || Object.keys(large).length !== 0) throw Error("wide length");
let bad = 0;
for (const n of [-1, 3.5, 4294967296]) {
  try { makeArray(n); } catch (error) { if (error instanceof RangeError) bad++; }
}
if (bad !== 3) throw Error("invalid lengths");
const array = makeArray(4300);
const child = {marker: 731};
array[3000] = {marker: -1};
array[4299] = 29;
array.fill(child, 0, 3500);
if (array[3000] !== child || array[4299] !== 29 || array.length !== 4300) throw Error("fill");
delete array[3000];
if (Object.hasOwn(array, 3000) || array[3000] !== undefined) throw Error("deleted sparse slot");
const partial = makeArray(3000);
partial.fill(-0, 1100, 2700);
if (Object.hasOwn(partial, 1099) || Object.hasOwn(partial, 2700) || 1 / partial[1100] !== -Infinity) {
  throw Error("partial numeric fill");
}
const a = [undefined, null];
a.length = 3000;
if (!(0 in a) || Object.hasOwn(a, 2)) throw Error("grown prefix");
const prefix = a.slice(0, 2);
const suffix = a.slice(-2);
if (prefix.length !== 2 || !Object.hasOwn(prefix, 0) || prefix[1] !== null ||
    suffix.length !== 2 || Object.keys(suffix).length !== 0) {
  throw Error("slice across implicit length");
}
a[2900] = 31;
a.length = 4;
a.length = 3000;
if (Object.hasOwn(a, 2900) || a[1] !== null || Object.hasOwn(a, 3)) throw Error("shrink and regrow");
class ChildArray extends Array {}
const sub = new ChildArray(72);
Object.defineProperty(ChildArray.prototype, "7", {get() { return 41; }});
if (!(sub instanceof ChildArray) || sub.length !== 72 || sub[7] !== 41 || Object.hasOwn(sub, 7)) {
  throw Error("subclass prototype");
}
const many = Array(1, -0, child);
if (many.length !== 3 || many[0] !== 1 || 1/many[1] !== -Infinity || many[2] !== child) throw Error("items");
if (typeof gc === "function") gc();
if (array[3499].marker !== 731 || array[3499] !== child || array[4299] !== 29) throw Error("fill roots");
console.log("array-implicit-holes-ok");
