"use strict";

function assert(condition, label) {
  if (!condition) throw Error(label);
}
function write(view, key, value) { view[key] = value; }
function read(view, key) { return view[key]; }

const bytes = new Uint8Array(4);
for (let i = 0; i < 700; i++) {
  write(bytes, i & 3, i);
  assert(read(bytes, i & 3) === (i & 255), "warm numeric element");
}
write(bytes, -0, 265);
assert(read(bytes, -0) === 9 && read(bytes, "0") === 9, "numeric minus zero");
let calls = 0;
const input = {valueOf() {
  calls++;
  if (typeof gc === "function") gc();
  return 131;
}};
write(bytes, "-0", input);
assert(read(bytes, "-0") === undefined && read(bytes, 0) === 9, "textual minus zero");
for (const key of [1.5, -1, NaN, Infinity, 1e21, "1.5", "NaN", "Infinity", "1e+21", "9007199254740992"]) {
  write(bytes, key, input);
  assert(read(bytes, key) === undefined, "invalid canonical index");
}
assert(calls === 11, "invalid indices convert their value");
for (const key of ["01", "1.0", "+0", "0x1", "1e21", "9007199254740993"]) {
  write(bytes, key, input);
  assert(read(bytes, key) === input, "noncanonical key remains an expando");
}
assert(calls === 11, "expandos never convert the assigned object");

const proto = {get inherited() { return this === bytes ? 26 : -1; }, "30": 29};
Object.setPrototypeOf(bytes, proto);
assert(read(bytes, "inherited") === 26 && read(bytes, 30) === undefined, "actual prototype");
const foreign = {};
assert(Reflect.set(bytes, "0", input, foreign) && foreign[0] === input, "foreign receiver slot");
assert(Reflect.set(bytes, "-0", input, foreign) && !Object.hasOwn(foreign, "-0"), "foreign invalid");
let keyOrder = "";
const key = {[Symbol.toPrimitive]() { keyOrder += "key "; return "2"; }};
const value = {valueOf() { keyOrder += "value"; return 77; }};
write(bytes, key, value);
assert(keyOrder === "key value" && read(bytes, 2) === 77, "key then value");
const proxy = new Proxy(bytes, {
  get(target, key) { return key === "0" ? 112 : Reflect.get(target, key); }
});
assert(read(proxy, -0) === 112, "proxy must observe the property key");

const backing = new ArrayBuffer(8, {maxByteLength: 16});
const fixed = new Uint16Array(backing, 2, 3);
const tracking = new Uint16Array(backing, 2);
write(fixed, 0, 271);
write(fixed, 0, {valueOf() { backing.resize(6); return 88; }});
assert(read(fixed, 0) === undefined && read(tracking, 0) === 271, "fixed view wholly out of bounds");
write(tracking, 2, {valueOf() { backing.resize(12); return 733; }});
assert(read(fixed, 0) === 271 && read(fixed, 2) === 733 && tracking.length === 5, "tracking growth");

const detached = new Uint8Array([17]);
Object.defineProperty(detached, "0", {value: {valueOf() {
  if (typeof gc === "function") gc();
  detached.buffer.transfer();
  return 95;
}}});
assert(read(detached, 0) === undefined && detached.length === 0, "define revalidates after conversion");

const big = new BigInt64Array(2);
write(big, 0, (1n << 64n) - 1n);
write(big, 1, {valueOf() {
  if (typeof gc === "function") gc();
  return (1n << 65n) + 15n;
}});
assert(read(big, 0) === -1n && read(big, "1") === 15n, "BigInt width and reentrant coercion");
let errors = 0;
try { write(big, -1, 3); } catch (e) { if (e instanceof TypeError) errors++; }
try { write(bytes, 50, 3n); } catch (e) { if (e instanceof TypeError) errors++; }
assert(errors === 2, "invalid indices reject cross-kind values");
const shared = new Int32Array(new SharedArrayBuffer(8));
write(shared, 0, -1);
assert(Atomics.add(shared, 0, 2) === -1 && read(shared, 0) === 1, "shared integer bits");
const floats = new Float16Array(2);
write(floats, 0, 1.0006);
write(floats, 1, -0);
assert(read(floats, 0) === 1.0009765625 && Object.is(read(floats, 1), -0), "binary16 conversion");

console.log("typed-array-indexed-keys-ok");
