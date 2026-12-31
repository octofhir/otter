// A read segment must release its slab before a store, then reload the live
// representation. The same call site also encounters growth, a setter and an
// abrupt key conversion. Every effect has an independent expected count.
"use strict";

function check(ok) {
    if (!ok) throw new Error("register store boundary");
}
function literal() { return [1, 2, 3, 4]; }
function change(a, i, value) {
    const before = a[i];
    a[i] = value;
    const after = a[i];
    return [before, after];
}
function write(a, i, value) { a[i] = value; }
function stamp(o, value) {
    o.a = value;
    o.b = o.a;
    o.c = o.b;
    o.d = o.c;
    o.e = o.d;
    o.f = o.e;
    o.g = o.f;
    o.h = o.g;
    o.tail = o.h;
    return o.tail;
}

let calls = 0, converted = 0, thrown = 0, sum = 0;
const setter = {set tail(value) { ++calls; this.stored = [value]; }};
const key = { [Symbol.toPrimitive]() { ++converted; throw 41; } };
for (let i = 0; i < 16; ++i) {
    const a = literal(), sibling = literal();
    const marker = {i};
    const [before, after] = change(a, -0, marker);
    check(before === 1 && after === marker && sibling[0] === 1);
    const [missing, added] = change(a, 37, marker);
    check(missing === undefined && added === marker && !(36 in a));
    const [old, current] = change(a, 0, -0);
    check(old === marker && Object.is(current, -0));
    const o = {};
    check(stamp(o, marker) === marker);
    check(stamp(o, a) === a && o.a[37] === marker);
    const inherited = Object.create(setter);
    check(stamp(inherited, marker) === undefined && inherited.stored[0] === marker);
    try { write(a, key, marker); } catch (e) { if (e === 41) ++thrown; }
    sum += o.tail[37].i;
}
check(sum === 120 && calls === 16 && converted === 16 && thrown === 16);
JSON.stringify([sum, calls, converted, thrown]);
