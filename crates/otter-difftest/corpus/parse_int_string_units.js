function read(string, radix) {
  return parseInt(string, radix);
}

let checksum = 0;
for (let i = 0; i < 2100; ++i) {
  const left = i % 2 ? "  +42" : "\u00a0-18";
  const string = left + "_".repeat(20) + "938141";
  checksum += read(string, 10);
  if (!Number.isNaN(read("font" + i, 10))) throw new Error("invalid decimal");
}
console.log(checksum);
const cases = [
  ["", 10], ["\u008515", 10], ["\ufeff-0\ud800", 10], ["-0", 36],
  ["0x321tail", 0], ["+0Xf", 16], ["-0x", 0], ["+0X18", 10],
  ["0x1" + "f".repeat(27), undefined], ["zz!", 36],
  ["9".repeat(40) + "tail", 10], ["\u2028 9007199254740993\u2603", 10],
  ["234", 4294967306], ["42", Infinity], ["123", 1],
];
for (const [input, radix] of cases) {
  const result = read(input, radix);
  console.log(result, Object.is(result, -0));
}
let order = "";
const input = {toString() { order += "s"; return "0x10"; }};
const radix = {valueOf() { order += "r"; return 16; }};
console.log(read(input, radix), order);

for (const [input, expected] of [
  ["0", 0], ["-000", -0], ["+000", 0], ["999999999", 999999999],
  ["-999999999", -999999999], ["1000000000", 1000000000], ["  -0", -0],
  ["1.5", 1.5], ["-4e2", -400], ["1\u00a0", 1], ["\u00851", NaN],
  ["0x40", 64], ["+", NaN], ["２", NaN],
]) {
  if (!Object.is(Number(input), expected)) throw new Error("decimal fast path");
}
