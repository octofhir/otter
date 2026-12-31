// Key coercion runs JS before lookup. Accessors must receive the moved object.
function exercise() {
  let count = 0;
  const token = {id: 42};
  const key = {
    [Symbol.toPrimitive]() {
      ++count;
      const trash = [{count}, {token}];
      return trash[0].count > 0 ? "slot" : "missing";
    }
  };
  const getter = function () { return this.saved; };
  const setter = function (v) { this.saved = v; };
  const objects = [{}, [], /abc/, new Map(), Math.abs, getter.bind(null), getter];
  for (const obj of objects) {
    Object.defineProperty(obj, "slot", {get: getter, set: setter, configurable: true});
    obj[key] = token;
    if (obj[key] !== token) throw new Error("lost keyed receiver");
    obj[13] = token;
    if (obj[13] !== token) throw new Error("lost numeric expando");
  }
  if (typeof key !== "object" || count !== 2 * objects.length)
    throw new Error("input key overwritten or coerced twice");
  return count;
}
console.log(exercise());
