function step(p, n) {
  let total = 0;
  for (let i = 0; i < n; ++i) {
    p[3] = (p[0] + p[1] + p[2] + i) & 255;
    total += p[3];
    p[0] = (p[3] + 15) & 127;
  }
  return total;
}

function engineKernel() {
  return step([1, 2, 3, 4], 1000000);
}
