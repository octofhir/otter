// Keep key identities and earlier entry values across collecting getters.
const token = Symbol("token");
const first = { id: 17 };
const target = {
  first,
  get second() {
    this.first = { id: 99 };
    return { id: 23 };
  },
  [token]: true,
};
const proxy = new Proxy(target, {
  ownKeys(obj) {
    return [token, "first", "second"];
  },
});
const keys = Reflect.ownKeys(proxy);
const entries = Object.entries(proxy);
const symbols = Object.getOwnPropertySymbols(proxy);
if (keys[0] !== token || symbols[0] !== token || entries[0][1] !== first)
  throw Error("lost key or entry");
function capture() {
  const values = Array.prototype.slice.call(arguments);
  return values[0] === first && values[1] === token;
}
if (!new Proxy(capture, { apply(fn, receiver, args) {
  return fn(...args);
} })(first, token)) throw Error("lost trap argument");
console.log(keys.length, entries[0][1].id + entries[1][1].id, target.first.id);
