// Truncate in a loop but keep full unsigned values for exits and returns.
(function () {
  function update(word, n, mask) {
    for (let i = 0; i < n; i++) {
      let next = (word ^ (i & 63)) >>> (i & 7);
      word = (next | mask) >>> 0;
    }
    return word;
  }
  const results = [];
  for (const initial of [4294967295, 2147483648, -1, 0.25, -0, NaN, 1e40]) {
    for (const mask of [-1, 0, -2147483648, 1, 1024]) {
      for (const n of [16003, 0, 1, 127, 128, 129]) {
        const result = update(initial, n, mask);
        results.push(result, Object.is(result, -0), result | 0);
      }
    }
  }
  return JSON.stringify(results);
})()
