function classify(values) {
  let value = values[0];
  return (value < 1 ? 1 : 0) | (value >= 1 ? 2 : 0) |
    (value === 0 ? 4 : 0) | (value !== 0 ? 8 : 0);
}

const values = [0.5];
for (let i = 0; i < 512; i++) {
  values[0] = i % 2;
  if (classify(values) !== (i % 2 ? 10 : 5)) throw Error("integer-valued double");
}
for (const [value, expected] of [[0.5, 9], [-0, 5], [NaN, 8], [Infinity, 10], [-Infinity, 9]]) {
  values[0] = value;
  if (classify(values) !== expected) throw Error("double comparison");
}
console.log("loaded double comparisons");
