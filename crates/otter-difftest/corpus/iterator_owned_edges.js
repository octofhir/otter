// The iterator owns both edges even after switching to its exhausted state.
const it = [1, 2].values();
const other = [3].values();
const marker = { id: 17 };
const key = Symbol("item");
const proto = Object.create(Object.getPrototypeOf(it));
let seen;
Object.defineProperty(proto, "record", {
    set(value) { seen = { owner: this, value }; }
});
Object.setPrototypeOf(it, proto);
it.record = marker;
if (!seen || seen.owner !== it || seen.value !== marker)
    throw Error("inherited setter");
Object.defineProperty(it, key, { value: marker });
it.extra = { owner: it };
for (let i = 0; i < 12; ++i) it.next();
if (Object.getPrototypeOf(it) !== proto || it[key] !== marker || it.extra.owner !== it ||
    other.extra !== undefined || other[key] !== undefined)
    throw Error("iterator edges");
Object.setPrototypeOf(it, null);
if (Object.getPrototypeOf(it) !== null || it[key] !== marker) throw Error("null override");
console.log(it[key].id);
