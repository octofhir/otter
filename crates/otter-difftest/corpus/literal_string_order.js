function range(value) {
  return value >= "0" && value <= "9";
}
function flipped(value) {
  return "0" <= value && "9" >= value;
}
function condition(first, second, hint) {
  let flag = false;
  if (hint) flag = first < "3";
  else flag = "3" < second;
  for (let i = 0; i < 3; i++) {
    if (first === second) flag = !flag;
    else if (i === 2) flag = flag || " " < second;
  }
  return flag ? 7 : 11;
}
const inputs = ["", "0", "08", "9", "90", "/", ":", "a", "é", "\u0100", "\uD800", "\0"];
const expected = [false, true, true, true, false, false, false, false, false, false, false, false];
let sum = 0;
for (let i = 0; i < 2200; i++) {
  const j = i % inputs.length;
  if (range(inputs[j]) !== expected[j] || flipped(inputs[j]) !== expected[j]) {
    throw Error("one-unit string ordering");
  }
  sum += condition(inputs[j], inputs[(i >> 2) % inputs.length], !!(i & 1));
}
const slice = ("prefix:é" + "a".repeat(64)).slice(7, 48);
const rope = "8" + "0123456789".repeat(9);
if (range(slice) || !range(rope) || range(NaN) || !range(4) || flipped(10) ||
    range(-1) || !flipped(3n)) throw Error("string ordering fallback");

let conversions = 0;
if (!range({ valueOf() { conversions++; return 7; } }) || conversions !== 2) {
  throw Error("ordered coercion");
}
console.log(sum, conversions);
