// Short numeric literals, exact double bits and independent escaped copies.
(function () {
  function integers(i) {
    const a = [1, 2, 3, 4, 5, 6, 7, 8];
    a[i & 7] += i;
    return a;
  }
  function doubles(i) {
    const a = [-0, 1.25, -2.5];
    a[2] += i;
    return a;
  }
  function readOnly() {
    return [1, 2, 3, 4];
  }
  let saved = [];
  let hash = 0;
  for (let i = 0; i < 1200; ++i) {
    let a = integers(i);
    let b = doubles(i);
    let c = readOnly();
    if (!(i & 63)) saved.push([i, a, b, c]);
    if (i === 900) c[0] = -3;
    hash += a[(i + 1) & 7] + b[1] + c[0];
  }
  for (const [i, a, b, c] of saved) {
    if (!Object.is(b[0], -0) || b[2] !== i - 2.5 || c[0] !== 1) throw new Error("shared");
    for (let j = 0; j < 8; ++j) {
      if (a[j] !== j + 1 + (j === (i & 7) ? i : 0)) throw new Error("copied");
    }
    delete a[3];
    a[9] = { i };
    hash += a[9].i + (3 in a ? 1 : 0);
  }
  return hash;
})()
