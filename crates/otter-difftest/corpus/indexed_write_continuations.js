// A hot computed assignment keeps its original receiver, key and value
// through a change of shape, a collecting conversion or a rejected write.
function assign(target, key, value) {
    "use strict";
    target[key] = value;
    return value;
}
const a = {x: 0}, b = {extra: 0, x: 0};
for (let i = 0; i < 1700; ++i) assign(i & 1 ? a : b, "x", i);
if (a.x !== 1699 || b.x !== 1698) throw 1;
const same = Symbol("x"), other = Symbol("x");
let calls = 0;
const proto = {
    set x(v) { ++calls; this.result = v; },
    set [same](v) { ++calls; this.result = v; }
};
const child = Object.create(proto);
const first = assign(child, "x", {marker: 11});
if (child.result !== first || child.x !== undefined) throw 2;
assign(child, other, 12);
assign(child, same, {marker: 13});
if (calls !== 2 || child.result.marker !== 13 || child[other] !== 12) throw 3;
const dict = {};
for (let i = 0; i < 53; ++i) assign(dict, "f" + i, i);
assign(dict, "f20", {marker: 20});
assign(dict, -3, 21);
if (dict.f20.marker !== 20 || dict["-3"] !== 21 || dict.f52 !== 52) throw 4;
const arr = [];
for (const k of ["x", same, -3, 32]) {
    assign(arr, k, 1);
    const next = assign(arr, k, {marker: 23});
    if (arr[k] !== next) throw 5;
}
if (arr.length !== 33 || arr[0] !== undefined) throw 6;
let conversions = 0;
const key = { [Symbol.toPrimitive]() { ++conversions; return same; } };
const proxy = new Proxy(child, { set(target, name, value, receiver) {
    ++calls;
    if (receiver !== proxy || name !== same || value.marker !== 25) throw 7;
    return false;
}});
let errors = 0;
function rejected(target, name, value = {marker: 25}) {
    try { assign(target, name, value); }
    catch (e) { if (e instanceof TypeError) { ++errors; return; } throw e; }
    throw 8;
}
rejected(proxy, key);
rejected(Object.freeze(a), "x");
rejected(Object.preventExtensions(b), "new");
if (conversions !== 1 || calls !== 3 || errors !== 3 || a.x !== 1699) throw 9;
const buf = new ArrayBuffer(4, {maxByteLength: 12});
const view = new Uint32Array(buf);
assign(view, 2, {valueOf() { ++conversions; buf.resize(12); return 47; }});
if (view[2] !== 47) throw 10;
assign(view, 1, {valueOf() { ++conversions; buf.resize(4); return 31; }});
assign(view, -0, 55);
for (const k of [-2, NaN, 1.5, Infinity, "-0"]) {
    assign(view, k, {valueOf() { ++conversions; return 99; }});
}
if (view[0] !== 55 || conversions !== 8 || view[1] !== undefined) throw 11;
const big = new BigInt64Array(1);
assign(big, -0, -19n);
rejected(big, -1, 25);
if (big[0] !== -19n || errors !== 4) throw 12;
const created = {};
const ephemeral = { [Symbol.toPrimitive]() { return Symbol("fresh"); } };
const rhs = assign(created, ephemeral, {marker: 93});
const keys = Object.getOwnPropertySymbols(created);
if (keys.length !== 1 || created[keys[0]] !== rhs || rhs.marker !== 93) throw 13;
console.log(a.x, calls, conversions, errors, view[0]);
