// Extracted, receiver and nested register calls with observable misses.
const mul = Math.imul;
const from = String.fromCodePoint;
function nested(f, x) {
    const twice = mul(x, 2);
    return f(twice);
}
function read(map, key) { return map.get(key); }
const map = new Map();
const key = {};
const value = { code: 17 };
map.set(key, value);
const array = [value, 1, 2];
let sum = 0;
for (let i = 0; i < 500; i++) {
    if (read(map, key) !== value || !array.includes(value)) throw 1;
    const code = nested(from, i & 127).charCodeAt(0);
    if (code !== (i & 127) * 2) throw 2;
    sum += code;
}
if (nested(from, 32769) !== "\ud800\udc02") throw 3;
let seen = "";
const coercion = {
    valueOf() { seen += "v"; map.set(key, { code: 42 }); return 4; }
};
if (nested(from, coercion).charCodeAt(0) !== 8 || seen !== "v") throw 4;
if (read(map, key).code !== 42) throw 5;
const original = map.get;
Object.defineProperty(map, "get", { get() {
    seen += "g";
    return function(k) { seen += "c"; return original.call(this, k); };
} });
if (read(map, key).code !== 42 || seen !== "vgc") throw 6;
let threw = false;
try { const get = original; get(key); } catch (e) { threw = e instanceof TypeError; }
if (!threw || !Object.is(Math.sign(-0), -0)) throw 7;
if (!Number.isNaN(Number("bad")) || parseInt("123x") !== 123) throw 8;
console.log(sum, seen, threw);
const predicate = Array.isArray;
const proto = Array.prototype;
if (!predicate(proto) || predicate(Object.create(proto)) || !predicate(new Proxy(proto, {}))) throw 9;
const revoked = Proxy.revocable(proto, {});
revoked.revoke();
let failed = false;
try { predicate(revoked.proxy); } catch (e) { failed = e instanceof TypeError; }
if (!failed) throw 10;
