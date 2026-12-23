// Constructor identity, both halves of an accessor, and a nested binding
// must survive collecting bootstrap and class creation.
const pair = Object.getOwnPropertyDescriptor(Object.prototype, "__proto__");
const token = {mark: 13};
const target = {};
pair.set.call(target, token);
if (pair.get.call(target) !== token || target.mark !== 13)
  throw new Error("broken prototype accessor");
if (Array.prototype.values !== Array.prototype[Symbol.iterator] ||
    Number.parseInt !== parseInt || !Array.prototype[Symbol.unscopables].includes)
  throw new Error("lost shared native identity");
if (Object.getPrototypeOf(Uint8Array) !== Object.getPrototypeOf(Int16Array) ||
    Uint8Array.prototype.BYTES_PER_ELEMENT !== 1)
  throw new Error("broken typed array lineage");
let total = 0;
for (let i = 0; i < 24; ++i) {
  class Base { get value() { return i; } }
  class Child extends Base { static make() { return new Child(); } }
  const instance = Child.make();
  if (instance.constructor !== Child || Object.getPrototypeOf(Child) !== Base)
    throw new Error("broken constructor backlink");
  total += instance.value;
}
console.log(total, pair.get.name, pair.set.length, Reflect.ownKeys(token)[0]);
