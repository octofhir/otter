// Exercises both fallthrough directions. An unordered comparison must
// remain false when the encoder inverts the branch for layout.
(function () {
  function classify(a, b) {
    let flags = 0;
    if (a < b) flags |= 1;
    if (a <= b) flags |= 2;
    if (a > b) flags |= 4;
    if (a >= b) flags |= 8;
    if (a === b) flags |= 16;
    if (a !== b) flags |= 32;
    if (a) flags |= 64;
    if (!(a < b)) flags |= 128;
    if (!(a <= b)) flags |= 256;
    if (!(a > b)) flags |= 512;
    if (!(a >= b)) flags |= 1024;
    return flags;
  }
  const values = [0.5, -0.25, NaN, Infinity, -Infinity, 0, -0, 9.25];
  let h = 0;
  for (let i = 0; i < 4096; ++i) {
    h = (Math.imul(h, 33) ^ classify(values[i & 7], values[(i >>> 3) & 7])) | 0;
  }
  if (classify(NaN, 1.25) !== 1952 || classify(0.25, NaN) !== 2016) {
    throw new Error("unordered");
  }
  return h;
})()
