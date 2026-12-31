// Packet edges, unaligned views, OSR and a limit beyond the checked view.
(function () {
  function ascending(a, end) {
    let i = 0;
    for (; i < end; ++i) a[i] = 0;
    return i;
  }
  function descending(a, n) {
    while (--n >= 0) a[n] = 0;
    return n;
  }
  function observed(a, n) {
    let sum = 0;
    while (--n >= 0) {
      sum += a[n];
      a[n] = 0;
    }
    return sum;
  }
  const words = new Uint16Array(2051);
  const view = words.subarray(1, 2050);
  let count = 0;
  for (let i = 0; i < 64; i++) {
    words.fill(5);
    count += descending(view, view.length);
    words.fill(3);
    count += ascending(view, view.length);
  }
  const data = [count, words[0], words[1], words[2049], words[2050]];
  for (const Type of [Uint16Array, Int32Array, Uint8Array, Uint8ClampedArray]) {
    const buffer = new Type(132);
    const a = buffer.subarray(1, 131);
    for (const clear of [ascending, descending]) {
      let hash = 0;
      for (const end of [0, 1, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 129, 130, 132]) {
        buffer.fill(7);
        hash += clear(a, end);
        for (let k = 0; k < buffer.length; ++k) {
          const expected = k > 0 && k <= end && k <= a.length ? 0 : 7;
          if (buffer[k] !== expected) throw new Error([Type.name, clear.name, end, k].join("/"));
        }
      }
      data.push(hash);
    }
    a.fill(2);
    data.push(observed(a, a.length));
  }
  return JSON.stringify(data);
})()
