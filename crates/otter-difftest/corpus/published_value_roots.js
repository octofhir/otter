// Growing a proxy's private fields must preserve every previous value.
class Base { constructor() { return new Proxy({}, {}); } }
class Child extends Base {
  #a = { n: 17 };
  #b = { n: 23 };
  #c = { n: 29 };
  static read(x) { return [x.#a, x.#b, x.#c]; }
}
const child = new Child();
const items = Child.read(child);
const map = new Map([[items[0], items[1]]]);
const set = new Set([items[2]]);
const entries = [...map.entries(), ...set.entries(), ...items.entries()];
if (entries[0][0] !== items[0] || entries[0][1] !== items[1] ||
    entries[1][0] !== entries[1][1] || entries[4][1] !== items[2])
  throw Error("wrong entry");
const promise = Promise.resolve(items[1]);
promise.owner = child;
try {
  throw Child.read(promise.owner);
} catch (caught) {
  console.log(caught[0].n, caught[1].n, caught[2].n, entries.length);
}
