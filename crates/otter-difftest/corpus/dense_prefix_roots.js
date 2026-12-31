// Prepending to shared literals must detach and widen before moving the tail.
function literal() { return [13, 14, 15]; }
const a = literal();
const untouched = literal();
if (a.unshift() !== 3 || a.unshift(10.5, 11, 12) !== 6) throw Error("length");
const keys = [];
const weak = new WeakMap();
const seen = new WeakSet();
for (let i = 0; i < 12; ++i) {
    const key = { id: i };
    keys.push(key);
    weak.set(key, { key, id: i });
    seen.add(key);
}
a.unshift(...keys);
const b = [0, ...a.values(), ...keys.values()];
for (let i = 0; i < keys.length; ++i) {
    const key = keys[i];
    if (a[i] !== key || b[i + 1] !== key || b[i + 19] !== key ||
        !seen.has(key) || weak.get(key).key !== key) throw Error("identity");
}
const c = literal();
c.unshift(keys[0], -0, 3.25, keys[1]);
if (!Object.is(c[1], -0) || c[3] !== keys[1]) throw Error("mixed");
console.log(a.length, a[12], a[17], b.length, c[4], untouched.join(","));
