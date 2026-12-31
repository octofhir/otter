// Check own storage and the live prototype chain without reading properties.
(function () {
  const ints = [1, , 3], doubles = [1.5, , -0], tagged = [null, , undefined];
  function present(key, value) { return key in value; }
  let hits = 0;
  for (let i = 0; i < 3000; ++i) {
    const key = i & 3;
    hits += present(key, ints) + present(key, doubles) + present(key, tagged);
  }
  if (hits !== 4500) throw Error("own membership");
  let calls = 0;
  const getter = { configurable: true, get() { ++calls; } };
  Object.defineProperty(tagged, "1", getter);
  if (!present(1, tagged) || calls) throw Error("own accessor");
  const sparse = [];
  sparse[1000000] = undefined;
  if (!present(1000000, sparse) || present(999999, sparse)) throw Error("sparse");
  Object.setPrototypeOf(doubles, null);
  Object.defineProperty(Array.prototype, "1", getter);
  try {
    if (!present(1, ints) || present(1, doubles) || calls) throw Error("inherited");
  } finally {
    delete Array.prototype[1];
  }
  if (present(1, ints)) throw Error("deleted");
  let traps = 0;
  Object.setPrototypeOf(ints, new Proxy({}, {
    has(target, key) { ++traps; return key === "1"; }
  }));
  if (!present(1, ints) || !present(0, ints) || traps !== 1) throw Error("trap count");
  doubles[-2] = true;
  if (!present(-2, doubles) || !present("x", { x: 0 })) throw Error("named");
  return hits + traps;
})()
