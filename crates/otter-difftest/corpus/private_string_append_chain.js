const seed = "with a stable prefix that already occupies a sequential string: ";
const unusual = ["", "λ", "\ud800", "longer"];
function appendLocal(initial, entries, count) {
  let value = initial;
  for (let i = 0; i < count; ++i) {
    value += entries[i & 3];
    if ((i & 7) === 1) {
      value += entries[0] + entries[1];
    } else {
      value += entries[2];
      value += entries[3] + entries[0];
    }
  }
  return value;
}
const short = ["x", "é", "y", "z"];
function referenceLocal(initial, entries, count) {
  const strings = [initial];
  for (let i = 0; i < count; ++i) {
    strings.push(entries[i & 3]);
    if ((i & 7) === 1) strings.push(entries[0], entries[1]);
    else strings.push(entries[2], entries[3], entries[0]);
  }
  return strings.join("");
}
let initial = seed;
const initialParts = [seed];
for (let i = 0; i < 75; i++) {
  const part = short[i & 3];
  initial += part;
  initialParts.push(part);
}
const initialized = initialParts.join("");
for (let i = 0; i < 13; ++i) {
  const result = appendLocal(initial, short, 190);
  if (result !== referenceLocal(initialized, short, 190)) throw Error("private append chain");
  if (initial !== initialized) throw Error("loop entry borrowed a buffered string");
}
if (appendLocal(initial, unusual, 17) !== referenceLocal(initialized, unusual, 17) ||
    appendLocal(initial, ["", "e", "a", "s"], 17) !==
      referenceLocal(initialized, ["", "e", "a", "s"], 17)) {
  throw Error("loop ownership on empty and wide suffixes");
}
console.log(initial.length, initialized.length);
