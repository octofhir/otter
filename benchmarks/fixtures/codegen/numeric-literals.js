function make(x, y) {
  const a = [x, y, x + 1, y - 2];
  a[1] += 1;
  return a;
}

function engineKernel() {
  let total = 0;
  for (let i = 0; i < 50000; i++) {
    const a = make(i, (i + 1) & 255);
    total += (a[1] + a[3]) ^ (a[0] - a[2]);
  }
  return total;
}
