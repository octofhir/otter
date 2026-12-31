// A warmed callback operation still observes own constructors, live
// species changes and inherited overrides. The default is the realm intrinsic.
(function () {
  const Original = Array;
  function copy(a) { return a.map(x => x + 1); }
  const rows = [1, 3, 8];
  for (let i=0; i<50; i++) if (copy(rows).join() !== "2,4,9") throw Error("plain");
  let gets = 0;
  const target = {};
  rows.constructor = { get [Symbol.species]() { gets++; return function(n) {
    if (n !== 3) throw Error("length");
    return target;
  }; } };
  if (copy(rows) !== target || target[2] !== 9 || gets !== 1) throw Error("own");
  delete rows.constructor;
  const desc = Object.getOwnPropertyDescriptor(Original, Symbol.species);
  Object.defineProperty(Original, Symbol.species, {configurable:true, get() { gets++; return null; }});
  if (copy(rows).join() !== "2,4,9" || gets !== 2) throw Error("inherited");
  Object.defineProperty(Original, Symbol.species, desc);
  globalThis.Array = function Changed() { throw Error("mutable global"); };
  try {
    const plain = {0: 3, length: 1};
    if (Original.prototype.map.call(plain, x => x + 1)[0] !== 4 ||
        Object.getPrototypeOf(copy(rows)) !== Original.prototype) throw Error("realm");
  } finally { globalThis.Array = Original; }
  return gets;
})()
