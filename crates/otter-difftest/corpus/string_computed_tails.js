function append(seed, parts, count, capture) {
  let result = seed;
  for (let i = 0; i < count; ++i) {
    result += parts[i & 3];
    if (capture && (i & 63) === 16) capture.push(result);
    result += parts[(i + 1) & 3] + parts[(i + 2) & 3];
  }
  return result;
}

const parts = ["a", "éf", "ghi", "jklm"];
const seed = "with a stable prefix that already occupies a sequential string: ";
let expected = seed;
for (let i = 0; i < 360; i++) {
  expected = expected.concat(parts[i & 3], parts[(i + 1) & 3], parts[(i + 2) & 3]);
}
for (let i = 0; i < 18; ++i) {
  const prior = [];
  const result = append(seed, parts, 360, prior);
  if (result !== expected) throw Error("computed Latin-1 append");
  let length = seed.length;
  let snapshot = 0;
  for (let j = 0; j < 360; j++) {
    length += parts[j & 3].length;
    if ((j & 63) === 16 && prior[snapshot++] !== expected.slice(0, length)) {
      throw Error("an append changed a previous string");
    }
    length += parts[(j + 1) & 3].length + parts[(j + 2) & 3].length;
  }
  const fork = prior[0];
  let suffix = "";
  for (let j = 0; j < 90; ++j) {
    suffix = suffix.concat(parts[j & 3], parts[(j + 1) & 3], parts[(j + 2) & 3]);
  }
  if (append(fork, parts, 90, null) !== fork + suffix) throw Error("buffered fork");
}

const unusual = ["", "λ", "\ud800", "longer"];
const mixed = append(seed, unusual, 9, null);
let reference = seed;
for (let i = 0; i < 9; i++) {
  reference = reference.concat(unusual[i & 3], unusual[(i + 1) & 3], unusual[(i + 2) & 3]);
}
if (mixed !== reference) throw Error("empty, wide, and large suffixes");
console.log(expected.length, mixed.length);
