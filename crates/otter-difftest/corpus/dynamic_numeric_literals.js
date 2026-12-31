// Repeated allocations should keep the same element type across tier changes.
(function () {
  function pair(x, y) {
    const a = [x, y, x + 1, y - 2];
    a[1] += 1;
    return a;
  }
  function sparse(x) {
    return [x, , 2, , x];
  }
  let hash = 0;
  for (let i = 0; i < 2400; i++) {
    const a = pair(i, i & 255);
    const b = sparse(-i - 1);
    hash += (a[1] + a[3]) ^ (a[0] - a[2]) ^ b[4];
    if (1 in b || 3 in b || !(4 in b)) throw new Error("hole");
  }
  const results = [hash];
  for (const x of [-2147483648, 2147483647, 4294967295, -0, 0.5, Infinity, NaN]) {
    const a = pair(x, 7);
    const b = sparse(x);
    results.push(a, b, Object.is(a[0], x), Object.is(b[4], x));
  }
  results.push(sparse("x"), sparse({ ok: true }), sparse(undefined));
  return JSON.stringify(results);
})()
