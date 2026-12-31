function check(value, ctor) {
  return value instanceof ctor;
}
function checkArray(value) {
  return value instanceof Array;
}
class Sub extends Array {}
const subclass = new Sub(1, 2);
const inherited = Object.create(Array.prototype);
const ordinary = [];
let hits = 0;
for (let i = 0; i < 650; i++) {
  if (!check(ordinary, Array) || !check(subclass, Array) || !check(subclass, Sub) ||
      !check(inherited, Array) || check(i, Array) || check("text", Array) ||
      !checkArray(ordinary) || checkArray(i) || checkArray("text")) {
    throw Error("array instanceof");
  }
  hits++;
}

Object.setPrototypeOf(ordinary, null);
if (check(ordinary, Array) || checkArray(ordinary)) throw Error("array prototype override");
let traps = 0;
const proxy = new Proxy([], {
  getPrototypeOf() { traps++; return Array.prototype; },
});
if (!check(proxy, Array) || traps !== 1) throw Error("prototype trap");

const original = Array;
globalThis.Array = function Replacement() {};
try {
  if (checkArray([])) throw Error("replaced global constructor");
} finally {
  globalThis.Array = original;
}
const functionPrototype = Object.getPrototypeOf(Array);
const customPrototype = Object.create(functionPrototype, {
  [Symbol.hasInstance]: { value: () => true },
});
Object.setPrototypeOf(Array, customPrototype);
try {
  if (!checkArray(2)) throw Error("inherited custom handler");
} finally {
  Object.setPrototypeOf(Array, functionPrototype);
}

let handlerCalls = 0;
Object.defineProperty(Array, Symbol.hasInstance, {
  configurable: true,
  value(value) { handlerCalls++; return value === 172; },
});
try {
  if (!check(172, Array) || check(subclass, Array) || !checkArray(172) ||
      checkArray(subclass) || handlerCalls !== 4) {
    throw Error("custom Array @@hasInstance");
  }
} finally {
  delete Array[Symbol.hasInstance];
}
if (!check(subclass, Array)) throw Error("restored handler");
console.log(hits, traps, handlerCalls);
