function put(object, key, value) { object[key] = value; }
function putStrict(object, key, value) {
  "use strict";
  object[key] = value;
}
function fill(object) {
  for (let i = 0; i < 150; i++) put(object, "entry-" + i, { index: i });
  return object;
}

let setters = 0;
const parent = { writable: 1 };
Object.defineProperties(parent, {
  inheritedSetter: {
    set(value) { setters++; this.fromSetter = value; },
  },
  inheritedConstant: { value: 7, writable: false },
});
const object = fill(Object.create(parent));
if (typeof gc === "function") gc();
for (let i = 0; i < 150; i++) put(object, "entry-" + i, { index: i * 3 });
put(object, "fresh-" + 151, { index: 151 });
put(object, "inherited" + "Setter", { index: 777 });
put(object, "inherited" + "Constant", 18);
put(object, "writ" + "able", 13);
let coerced = 0;
put(object, { toString() { coerced++; return "coerced"; } }, 17);
if (typeof gc === "function") gc();

const nullParent = fill(Object.create(null));
put(nullParent, "__" + "proto__", { index: 23 });
const surrogate = String.fromCharCode(0xd800);
put(nullParent, surrogate, { index: 29 });
const readOnly = "entry-8";
Object.defineProperty(nullParent, readOnly, { writable: false });
put(nullParent, readOnly, { index: 31 });
let strictErrors = 0;
try { putStrict(nullParent, readOnly, 9); }
catch (e) { if (!(e instanceof TypeError)) throw e; strictErrors++; }
Object.preventExtensions(nullParent);
put(nullParent, "discarded", 41);
try { putStrict(nullParent, "discarded", 41); }
catch (e) { if (!(e instanceof TypeError)) throw e; strictErrors++; }

let proxySets = 0;
const proxy = new Proxy({}, {
  set(target, key, value, receiver) {
    proxySets++;
    Object.defineProperty(receiver, key, { value, configurable: true, writable: true });
    return true;
  },
});
Object.setPrototypeOf(object, proxy);
put(object, "viaProxy", { index: 47 });
if (typeof gc === "function") gc();

const keys = Object.keys(object);
if (keys[0] !== "entry-0" || keys[149] !== "entry-149" || keys[150] !== "fresh-151" ||
    keys[151] !== "fromSetter" || keys[152] !== "writable" || keys[153] !== "coerced" ||
    setters !== 1 || coerced !== 1 || proxySets !== 1 || strictErrors !== 2 ||
    object["entry-68"].index !== 204 || object.fromSetter.index !== 777 ||
    Object.hasOwn(object, "inheritedConstant") || parent.writable !== 1 ||
    nullParent.__proto__.index !== 23 || nullParent[surrogate].index !== 29 ||
    nullParent[readOnly].index !== 8 || Object.hasOwn(nullParent, "discarded")) {
  throw Error("computed dictionary Set");
}
console.log(object["fresh-151"].index, object.viaProxy.index, keys.length, Object.keys(nullParent).length);
