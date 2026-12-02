// Repeated config copies share a shape. A different value at the same slot
// invalidates a constant read even when a compiled caller is still active.
(function () {
  const defaults = {
    a: 0, b: 0, c: 0, d: 0, e: 0, f: 0, g: 0, h: 0,
    i: 0, j: 0, k: 0, l: 0, m: 0, n: 0, o: 0, p: 0, enabled: false
  };
  function copy() {
    const result = {};
    for (const k in defaults) result[k] = defaults[k];
    return result;
  }
  function read(x) { return x.enabled; }
  function set(x, value) { x.enabled = value; }
  const a = copy(), b = copy();
  for (let i = 0; i < 1200; i++) {
    set(a, false);
    if (read(a) !== false || read(b) !== false) throw Error("constant field");
  }
  for (const value of [6, true, undefined, {}, null, false, 7, -0]) {
    set(a, value);
    if (!Object.is(read(a), value) || read(b) !== false) throw Error("widened field");
  }
  if (Object.keys(a).join() !== Object.keys(defaults).join()) throw Error("key order");
  return "boolean fields passed";
})()
