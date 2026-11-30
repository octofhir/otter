// Numeric holes retain Int32 payloads, including across widening and a
// collection. Inherited indexed accessors still own the observable path.
"use strict";
function reverseFill(array, n) {
    while (--n >= 0) array[n] = (n * 17 - 4) | 0;
}
function get(array, i) { return array[i]; }
function put(array, i, value) { array[i] = value; }

let total = 0;
for (let round = 0; round < 1800; ++round) {
    const array = round & 1 ? new Array(81) : [];
    reverseFill(array, 81);
    delete array[64];
    total += get(array, 63);
    if (get(array, 64) !== undefined) throw Error("hole read");
    put(array, 64, -2147483648);
    total += get(array, 64) >>> 31;
}
console.log(total);

function literal() { return [1, , 3, , -2147483648]; }
const left = literal(), right = literal();
put(left, 1, 2);
console.log(left.join(","), right.join(","), Object.hasOwn(right, 1));
const values = new Array(75);
reverseFill(values, 75);
delete values[64];
put(values, 1, -0);
put(values, 2, NaN);
console.log(Object.is(get(values, 1), -0), Number.isNaN(get(values, 2)), get(values, 64));
values.copyWithin(62, 63, 66);
console.log(values[62], Object.hasOwn(values, 63), values[64]);
values.length = 63;
reverseFill(values, 63);
const copy = values.slice(58, 63);
console.log(copy.join(","), values.pop(), values.length);
put(values, 63, { held: 19 });
if (typeof gc === "function") { gc(); gc(); }
console.log(get(values, 63).held, Object.hasOwn(values, 62));

let reads = 0, writes = 0;
const prototype = Object.create(Array.prototype);
Object.defineProperty(prototype, "4", {
    get() { ++reads; return 88; },
    set(value) { writes += value; },
});
const exotic = new Array(12);
Object.setPrototypeOf(exotic, prototype);
console.log(get(exotic, 4));
put(exotic, 4, 27);
console.log(reads, writes, Object.hasOwn(exotic, 4), get(exotic, 5));
