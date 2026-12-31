// Every getter, trap and key conversion must observe the last committed
// register values, including when it allocates or throws.
"use strict";
function check(ok) {
    if (!ok) throw new Error("register read boundary");
}
let seen = "", count = 0;
function read(o, k) {
    if (!(k in o)) return "missing";
    const v = o[k];
    return typeof v === "object" && v instanceof Marker ? +v : typeof v;
}
class Marker {
    [Symbol.toPrimitive](hint) {
        seen += hint === "number" ? "N" : "?";
        return [++count][0];
    }
}
const named = {x: true};
const sym = Symbol("key");
const base = {
    get [sym]() {
        seen += "G";
        return new Marker();
    }
};
const proxy = new Proxy(Object.create(base), {
    has(o, k) { seen += "H"; return k in o; },
    get(o, k) { seen += "R"; return o[k]; }
});
const key = {
    [Symbol.toPrimitive](hint) {
        seen += hint === "string" ? "K" : "?";
        return sym;
    }
};
const abrupt = { [Symbol.toPrimitive]() { seen += "T"; throw [13]; } };
for (let i = 0; i < 12; ++i) {
    check(read(named, "x") === "boolean");
    check(read(named, "z") === "missing");
    check(read(proxy, key) === i + 1);
    let caught;
    try { read(proxy, abrupt); } catch (e) { caught = e[0]; }
    check(caught === 13 && seen === "KHKRGNT");
    seen = "";
}
check(count === 12);
count;
