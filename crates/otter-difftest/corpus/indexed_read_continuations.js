// Reads alternate live array bases. No code or storage from the first
// sequence can survive the assignment, widening or an inherited getter.
function mix(a, b, c, i) {
    return a[i] + b[i] + a[i] + c[i] + b[i] + a[i];
}
function read(a, key) { return a[key]; }
const a = [2, 7], b = [3.25, 6.5], c = [8, 9];
let sum = 0;
for (let i = 0; i < 1700; ++i) sum += mix(a, b, c, i & 1);
if (sum !== 53975 || mix(a, b, c, -0) !== 20.5) throw 1;
a[0] = 3.5;
if (mix(a, b, c, 0) !== 25) throw 2;
const text = "éA\ud800\udc42";
if (read(text, -0) !== "é" || read(text, 1) !== "A" ||
    read(text, 2).charCodeAt(0) !== 0xd800 || read(text, 3).charCodeAt(0) !== 0xdc42) throw 3;
let rope = "abcd";
for (let n = 0; n < 8; ++n) rope += rope;
rope += text;
if (read(rope, 1024) !== "é" || read(rope, 1026).charCodeAt(0) !== 0xd800) throw 4;
const slice = rope.slice(4, 1028);
if (read(slice, 1021) !== "A" || read(slice, 1023).charCodeAt(0) !== 0xdc42) throw 5;
const ints = new BigInt64Array([-5n, 9n]);
if (read(ints, -0) !== -5n || read(ints, 2) !== undefined || read(ints, -1) !== undefined) throw 6;
const buf = new ArrayBuffer(8, {maxByteLength: 16});
const floats = new Float32Array(buf);
floats[1] = 2.5;
if (read(floats, 1) !== 2.5 || read(floats, 1.5) !== undefined || read(floats, "-0") !== undefined) throw 7;
let conversions = 0;
const key = { toString() { ++conversions; buf.resize(4); return "1"; } };
if (read(floats, key) !== undefined || conversions !== 1) throw 8;
let hits = 0;
Object.defineProperty(String.prototype, "4", {
    configurable: true, get() { hits++; return "past"; }
});
if (read(text, 4) !== "past" || read(text, 2).charCodeAt(0) !== 0xd800 || hits !== 1) throw 9;
delete String.prototype[4];
const hole = [4, , 6];
const proto = Object.create(Array.prototype);
Object.defineProperty(proto, "1", { get() {
    if (this !== hole) throw 10;
    ++hits;
    return 42;
} });
Object.setPrototypeOf(hole, proto);
if (read(hole, 1) !== 42 || hits !== 2) throw 11;
const obj = { get key() { ++hits; return 19; } };
if (read(obj, {toString() { ++conversions; return "key"; }}) !== 19 || hits !== 3 || conversions !== 2) throw 12;
console.log(sum, hits, conversions);
