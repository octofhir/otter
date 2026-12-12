function mix(n, x, factor) {
  let y = 7;
  for (let i = 0; i < n; ++i) {
    x = (Math.imul(x, factor) + i) | 0;
    y = (y - Math.imul(x, i)) | 0;
    x = Math.imul(33, x) ^ (y >>> 7);
  }
  return x ^ y;
}

function engineKernel() {
  return mix(1000000, -12345, 65537);
}
