"use strict";

function put(target, key, value) { target[key] = value; }

const symbol = Symbol("straddles the shaped key path");
const prototype = {};
const names = ["left", "right", "\ud800", "é", "13", symbol];
let checksum = 0;
for (let i = 0; i < 600; i++) {
  const target = Object.create(prototype);
  const key = names[i % names.length];
  const child = { index: i };
  put(target, key, child);
  if (!Object.hasOwn(target, key) || target[key] !== child ||
      Reflect.ownKeys(target).length !== 1) throw Error("prepared append");
  if ((i & 127) === 1 && typeof gc === "function") gc();
  put(target, key, { index: i + 1 });
  checksum += target[key].index;
}

let hits = 0;
Object.defineProperty(prototype, "left", {
  configurable: true,
  set(child) { hits += child.index; this.seen = child; }
});
const target = Object.create(prototype);
put(target, "left", { index: 23 });
if (hits !== 23 || Object.hasOwn(target, "left") || target.seen.index !== 23) {
  throw Error("inherited setter");
}
Object.defineProperty(prototype, "left", { configurable: true, value: 18, writable: false });
try {
  put(target, "left", { index: 31 });
  throw Error("inherited readonly store did not throw");
} catch (e) {
  if (!(e instanceof TypeError) || target.left !== 18 || Object.hasOwn(target, "left")) throw e;
}
Object.defineProperty(prototype, "left", { configurable: true, value: 18, writable: true });
put(target, "left", { index: 47 });
if (!Object.hasOwn(target, "left") || target.left.index !== 47 || prototype.left !== 18) {
  throw Error("inherited writable data");
}
Object.preventExtensions(target);
try {
  put(target, "right", { index: 55 });
  throw Error("nonextensible store did not throw");
} catch (e) {
  if (!(e instanceof TypeError) || Object.hasOwn(target, "right")) throw e;
}

const table = Object.create(null);
for (let i = 0; i < 100; i++) put(table, "x" + i, { index: i });
if (typeof gc === "function") gc();
for (let i = 0; i < 100; i++) if (table["x" + i].index !== i) throw Error("dictionary value");
if (Object.keys(table).join(",") !== Array.from({length: 100}, (_, i) => "x" + i).join(",")) {
  throw Error("dictionary order");
}
console.log("keyed-shape-add:" + (checksum + hits));
