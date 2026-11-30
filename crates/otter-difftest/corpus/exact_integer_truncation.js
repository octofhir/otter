// A transient Number product is larger than int32, but below 2^53.
// The mask must observe its exact low bits through both normal and OSR entry.
function mix(values, seed) {
  const multiplier = 52845;
  const offset = 22719;
  let word = seed;
  for (let i = 0; i < values.length; ++i) {
    word = (((values[i] | 0) + word) * multiplier + offset) & 65535;
  }
  return word;
}

function inexact(value) {
  return (((value | 0) * 2147483647) + 31) | 0;
}

function both(value) {
  const full = (value | 0) * 52845 + 22719;
  return [full, full | 0];
}

const input = Array.from({length: 68}, (_, i) => (i * 67108863) | 0);
let sum = 0;
for (let i = 0; i < 680; ++i) {
  sum += mix(input, i) + inexact(i * 1193407);
}
console.log(sum);
for (const n of [-2147483648, -2147483647, -1, -0, 0, 1, 2147483647]) {
  const result = both(n);
  console.log(n, result[0], result[1], inexact(n));
}
