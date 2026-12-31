// Integer instruction selection, including a product needed at an eager exit.
(function () {
  function hash(x, y, count) {
    let sum = 0;
    while (--count >= 0) {
      const a = (Math.imul(x, y) + sum) | 0;
      const b = (x - Math.imul(a, y)) | 0;
      x = Math.imul(b, 33) ^ Math.imul(-7, x);
      sum = (Math.imul(8, a) + x) | 0;
    }
    return [x, sum >>> 0, x >>> -32, sum >>> 1];
  }
  function guarded(x, y, item) {
    const product = Math.imul(x, y);
    const acc = (item.n + product) | 0;
    return product ^ acc;
  }
  const item = {n: 3};
  let x = 0;
  for (let i = 1; i <= 600; ++i) x ^= guarded(i, 0x7fffffff, item);
  let reads = 0;
  const changed = guarded(0x7fffffff, -7, {get n() { ++reads; return 1.5; }});
  return JSON.stringify([hash(-1, 65537, 4000), hash(0x7fffffff, -1, 257),
                         hash(-2147483648, 1, 2), x, changed, reads]);
})()
