function decode(value) {
  return parseInt(value, 10);
}
const inputs = ["0", "-0", "+9!", "419", "-98765432", "999999999", "",
                ".", "N4", "-", "0x16", "172.8", "  -7", "\xA0123", "\v11",
                "\u200313", "\x8525", "12345678901234567890", 134, -7, 1e23];
const expected = [0, -0, 9, 419, -98765432, 999999999, NaN,
                  NaN, NaN, NaN, 0, 172, -7, 123, 11,
                  13, NaN, 12345678901234567000, 134, -7, 1];
let checksum = 0;
for (let round = 0; round < 550; ++round) {
  for (let i = 0; i < inputs.length; ++i) {
    const value = decode(inputs[i]);
    if (!Object.is(value, expected[i])) throw Error("decimal int " + i + " = " + value);
    checksum = (checksum + (value | 0)) | 0;
  }
}
let coercions = 0;
const object = {toString() { coercions++; return "-42n"; }};
if (decode(object) !== -42 || coercions !== 1) throw Error("parseInt coercion");
const saved = parseInt;
try {
  globalThis.parseInt = (value, radix) => value.length + radix;
  if (decode("abc") !== 13) throw Error("replacement parseInt");
} finally {
  globalThis.parseInt = saved;
}
console.log(checksum, coercions);
