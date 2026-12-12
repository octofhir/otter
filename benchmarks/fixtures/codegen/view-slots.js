function readBytes(bytes, n) {
  let total = 0;
  for (let i = 0; i < n; i++) {
    bytes[0] = i;
    total += bytes[3] + bytes[2] + bytes[1] + bytes[0];
  }
  return total;
}

function engineKernel() {
  return readBytes(new Uint8Array([1, 2, 3, 4]), 1000000);
}
