// Signed integer names share atoms with strings. Only nonnegative indices
// are dense elements. A dictionary miss must use the original receiver.
(function () {
  "use strict";
  function update(a, k, v) {
    const before = a[k];
    a[k] = v;
    return before;
  }
  function run(a) {
    let sum = 0;
    const keys = [-1, -1025, -2147483648, 0, 1, -2];
    for (let i = 0; i < 2000; i++) {
      const k = keys[i % keys.length];
      sum += update(a, k, i) | 0;
      if (a[String(k)] !== i) throw new Error("key alias");
    }
    return sum;
  }
  const a = [0, 1];
  const out = [run(a), run({})];
  for (let i = 3; i <= 96; ++i) a[-i] = i;
  delete a[-20];
  out.push(run(a), a.length, a[-0], a["-0"], a[-1025]);
  const ref = {value: 42};
  update(a, -15, ref);
  if (a[-15] !== ref) throw new Error("dictionary pointer");
  let reads = 0, writes = 0;
  const proto = Object.create(Array.prototype);
  Object.defineProperty(proto, "-20", {
    get() { if (this !== a) throw new Error("get"); reads++; return this[0]; },
    set(v) { if (this !== a) throw new Error("set"); writes++; this[0] = v; }
  });
  Object.setPrototypeOf(a, proto);
  for (let i = 0; i < 200; i++) update(a, -20, i);
  out.push(reads, writes, a[0], Object.hasOwn(a, "-20"));
  if (reads !== 200 || writes !== 200) throw new Error("accessor");
  Object.defineProperty(a, "-1", {writable:false});
  Object.preventExtensions(a);
  for (const k of [-1, -12345]) {
    try { update(a, k, 1); throw new Error("accepted"); }
    catch (e) { if (!(e instanceof TypeError)) throw e; }
  }
  out.push(update(a, -2, 70), a[-2], a[-1], a.length);
  return JSON.stringify(out);
})()
