// Scaled immediate offsets, the first register-only offset, and a short view.
(function () {
  function update(a, x) {
    a[0] = 0;
    a[1] = x;
    a[4095] = x + 1;
    a[4096] = x - 1;
    return a[4096] + a[4095] - a[1] + a[0];
  }
  function overlap(a, b, x) {
    a[1] = x;
    b[2] = x + 1;
    return a[1];
  }
  function coordinates(p) {
    const old = p[3];
    p[3] = p[2] + p[1] - p[0];
    return old + p[3];
  }
  const results = [];
  for (const Type of [Int16Array, Uint8Array, Uint8ClampedArray, Int8Array,
                      Uint16Array, Int32Array, Uint32Array, Float32Array, Float64Array]) {
    const view = new Type(4097);
    let sum = 0;
    for (let i = 0; i < 400; ++i) sum += update(view, 7 * i - 1025);
    results.push(sum, update(view, 16777217.5), update(view.subarray(2), 13));
  }
  const words = new Int32Array(8);
  const halves = new Uint16Array(words.buffer);
  let total = 0;
  for (let i = 0; i < 500; ++i) total += overlap(words, halves, i);
  const p = [4, 3, 2, 1];
  for (let i = 0; i < 500; ++i) total += coordinates(p);
  delete p[3];
  results.push(total, coordinates(p), p[3]);
  return JSON.stringify(results);
})()
