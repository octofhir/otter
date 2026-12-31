function make(x, y) {
  return [x, y, -0, x + 1, , y + 2];
}

function engineKernel() {
  let total = 0;
  for (let i = 0; i < 50000; i++) {
    const a = make(i, (i & 255) + 0.25);
    total += a[1] + a[5] + a[3] - a[0];
  }
  return total;
}
