// A local write must survive publication at a later operation, including
// in nested calls with the same object passed through several registers.
function replace(o, value) { o.field = value; return o.field; }
function write(a, i, value) { a[i] = value; return a[i]; }
function inner(a, b, i, value) {
    a[0] = a[0] + 1;
    b[i] = value;
    return a[0];
}
function outer(a, b, i, value) { return inner(a, b, i, value) + a[0]; }
const cell = {field: 1}, counter = [0], data = [4, 8];
const view = new Uint16Array(4);
for (let n = 0; n < 1300; ++n) {
    if (replace(cell, n) !== n || write(view, n & 3, n + 65536) !== n) throw 1;
    if (outer(counter, data, n & 1, n) !== 2 * (n + 1)) throw 2;
}
const old = [cell, data, counter];
let setters = 0;
const proto = {set field(v) {
    ++setters;
    this.actual = {held: v};
}};
const child = Object.create(proto);
if (replace(child, 21) !== undefined || setters !== 1 || child.actual.held !== 21) throw 3;
let traps = 0;
const proxy = new Proxy(data, {set(o, key, v) {
    ++traps;
    if (key !== "0" || counter[0] !== 1301) throw 4;
    o[key] = {value: v};
    return true;
}});
const marker = {name: "after"};
if (outer(counter, proxy, 0, marker) !== 2602 || traps !== 1 || data[0].value !== marker) throw 5;
if (outer(counter, data, 97, marker) !== 2604 || data.length !== 98 || data[97] !== marker) throw 6;
let conversions = 0;
const key = {[Symbol.toPrimitive]() {
    ++conversions;
    if (counter[0] !== 1303) throw 7;
    return 2;
}};
if (outer(counter, view, key, {valueOf() { ++conversions; return 9; }}) !== 2606) throw 8;
if (view[2] !== 9 || conversions !== 2) throw 9;
if (replace(cell, marker) !== marker || write(data, 1, marker) !== marker) throw 10;
for (let i = 0; i < 32; ++i) write(data, i + 2, {i});
if (old[0].field !== marker || old[1][1] !== marker || old[1][2].i !== 0) throw 11;
if (outer(counter, counter, 0, 4) !== 8) throw 12;
console.log(old[2][0], data[97].name, setters, traps, conversions, view[2]);
function replaceKey(object, key, value) { object[key] = value; return object[key]; }
function replaceSymbol(object, key, value) { object[key] = value; return object[key]; }
function replaceIndex(object, key, value) { object[key] = value; return object[key]; }
const s1 = Symbol("field"), s2 = Symbol("field");
const obj = {field: 0, [s1]: 1, 17: 2};
for (let i = 0; i < 1500; ++i) {
    if (replaceKey(obj, "field", i) !== i) throw 13;
    if (replaceSymbol(obj, s1, i+1) !== i+1) throw 14;
    if (replaceIndex(obj, 17, i+2) !== i+2) throw 15;
}
replaceKey(obj, "different", 31);
replaceSymbol(obj, s2, 32);
replaceIndex(obj, "17", 33);
if (obj.field !== 1499 || obj.different !== 31 || obj[s1] !== 1500 || obj[s2] !== 32 || obj[17] !== 33) throw 16;
let observed = 0;
Object.defineProperty(obj, "field", {
    get() { ++observed; return this.different; },
    set(v) { ++observed; this.different = v; }
});
if (replaceKey(obj, "field", marker) !== marker || observed !== 2) throw 17;
console.log(obj[s1], obj[s2], obj[17], observed);
