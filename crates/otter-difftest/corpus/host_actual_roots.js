// A host call may collect while reading a list or looking up a proxy trap.
function check(first, last) {
  "use strict";
  if (!arguments.length) return this === undefined ? 1 : 2;
  if (this !== first || last !== first) throw Error("lost argument alias");
  return first.id;
}

const item = { id: 7 };
const proxy = new Proxy(check, {
  get apply() {
    const temporary = { value: item };
    if (typeof gc === "function") gc();
    if (temporary.value !== item) throw Error("trap lookup");
    return undefined;
  }
});
const list = {
  length: 2,
  get 0() {
    if (typeof gc === "function") gc();
    return item;
  },
  get 1() { return [item].pop(); }
};

console.log(check.call(), check.call(item), proxy.call(item, item, item),
            check.apply(item, list), Reflect.apply(proxy, item, list));
