let data = new Uint8Array(1024);

function scan(left, right, count, initial) {
  let sum = initial | 0;
  for (let index = 0; index < count; index++) {
    const leftByte = data[left + index];
    const difference = leftByte - data[right + index];
    if (difference !== 0) return difference;
    sum += leftByte;
  }
  return sum;
}

const left = 5, right = 541;
for (let i = 0; i < 410; i++) {
  data[left + i] = data[right + i] = ((i * 37) + 1) & 255;
}
let expected = 0;
for (let i = 0; i < 257; i++) expected += data[left + i];
for (let i = 0; i < 1200; i++) {
  if (scan(left, right, 257, i & 15) !== expected + (i & 15)) {
    throw new Error("sum or scalar tail changed");
  }
}
let partial = 0;
for (let i = 0; i <= 144; i++) {
  if (scan(left, right, i, 3) !== partial + 3) throw new Error("packet boundary " + i);
  partial += data[left + i];
}

for (let lane = 0; lane < 144; lane++) {
  const i = right + lane, saved = data[i], replacement = (saved + 73) & 255;
  data[i] = replacement;
  if (scan(left, right, 257, 0) !== saved - replacement) {
    throw new Error("went past a mismatch at " + lane);
  }
  data[i] = saved;
}
if (scan(left, right, 257, 2147483646) !== expected + 2147483646) {
  throw new Error("sum overflow replay changed");
}

if (!Number.isNaN(scan(1019, 1019, 6, 0))) {
  throw new Error("went past the view");
}
data = new Uint8Array(new SharedArrayBuffer(256));
data[5] = data[150] = 137;
if (scan(5, 150, 32, 0) !== 137) throw new Error("shared view changed");
const moved = new Uint8Array(128);
data = moved;
if (scan(0, 20, 32, 0) !== 0) throw new Error("local view changed");
moved.buffer.transfer();
if (!Number.isNaN(scan(0, 20, 32, 0))) throw new Error("detached view changed");
console.log("ok:typed-compare-packet", expected);
