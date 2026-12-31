function step(buf, n) {
  let total = 0;
  while (--n >= 0) {
    const v = buf[n & 7];
    if (v & 1) total += (v ^ n) & 255;
    else total += (v + n) & 255;
  }
  return total;
}

function engineKernel() {
  return step([3, 4, 2, 7, 1, 6, 5, 8], 1000000);
}
