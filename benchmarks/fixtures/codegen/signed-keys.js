function updateWindow(a, n) {
  let sum = 0;
  for (let i = 0; i < n; i++) {
    const k = (i & 255) - 128;
    sum = (sum + a[k]) | 0;
    a[k] = i;
  }
  return sum;
}

function engineKernel() {
  const a = [];
  for (let k = 0; k < 128; k++) a[k] = k;
  for (let k = -128; k < 0; k++) a[k] = k;
  return updateWindow(a, 16384) ^ a[-23] ^ a[111] ^ a.length;
}
