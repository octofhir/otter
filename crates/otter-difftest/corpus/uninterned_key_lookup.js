function get(target, key) { return target[key]; }

const root = { stable: 3 };
const mid = Object.create(root);
const leaf = Object.create(mid);
const dictionary = Object.create(root);
for (let i = 0; i < 100; i++) dictionary["dict_" + i] = i;

let misses = 0;
for (let i = 0; i < 1800; i++) {
  const key = ["fresh_name_", i, "_unknown"].join("");
  const target = (i & 1) ? leaf : dictionary;
  if (get(target, key) !== undefined) throw Error("unlisted ordinary key");
  if (get(target, "stable") !== 3) throw Error("interned inherited key");
  ++misses;
}
const late = ["a_fresh_", 98237, "_after_the_probe"].join("");
if (get(leaf, late) !== undefined) throw Error("initial absence");
let getterCalls = 0;
Object.defineProperty(root, late, {
  configurable: true,
  get() { getterCalls++; return 37; }
});
if (get(leaf, late) !== 37 || get(dictionary, late) !== 37 || getterCalls !== 2) {
  throw Error("interned after first absence");
}
delete root[late];

let trapCalls = 0;
const proxy = new Proxy(Object.create(null), {
  get(target, key, receiver) {
    ++trapCalls;
    if (receiver !== opaque) throw Error("receiver forwarded to proxy");
    return 61;
  }
});
const opaque = Object.create(proxy);
if (get(opaque, ["unknown_", 533, "_proxy"].join("")) !== 61 || trapCalls !== 1) {
  throw Error("opaque prototype must observe uninterned key");
}
const stringWrapper = Object("abcdefgh");
if (get(stringWrapper, ["", 6].join("")) !== "g") throw Error("exotic string index");
const symbol = Symbol("unrecorded");
if (get(leaf, symbol) !== undefined) throw Error("unrecorded symbol");
Object.defineProperty(mid, symbol, { value: 73, configurable: true });
if (get(leaf, symbol) !== 73) throw Error("minted inherited symbol");
if (typeof gc === "function") gc();
if (get(leaf, late) !== undefined || get(dictionary, "dict_91") !== 91) {
  throw Error("updated prototype or dictionary after GC");
}
console.log("uninterned-key:" + misses + ":" + getterCalls + ":" + trapCalls);
