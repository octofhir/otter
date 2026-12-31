// Warm character creation and literal comparisons, then exercise their exits.
(() => {
  function separator(c) { return c == " " || c == "\r" || c == "\n"; }
  function unit(code) { return String.fromCharCode(code); }
  const chars = [32, 97, 13, 90, 10, 233];
  let hits = 0;
  for (let i = 0; i < 6000; ++i) {
    if (separator(unit(chars[i % chars.length]))) ++hits;
  }
  if (hits !== 3000) throw Error("separator count");
  let conversions = 0;
  const operand = {valueOf() { ++conversions; return 97; }};
  if (separator(operand) || conversions !== 3 || !separator(0)) throw Error("loose equality");
  const codes = [0x123400e9, -65535.9, 2 ** 40 + 65, 0xd812, -1, Infinity, NaN, operand];
  const units = [233, 1, 65, 0xd812, 65535, 0, 0, 97];
  for (let i = 0; i < codes.length; ++i) {
    if (unit(codes[i]).charCodeAt(0) !== units[i]) throw Error("code at " + i);
  }
  if (conversions !== 4) throw Error("duplicate conversion");
  const original = String.fromCharCode;
  try {
    String.fromCharCode = n => "replaced" + n;
    if (unit(7) !== "replaced7") throw Error("callee identity");
  } finally {
    String.fromCharCode = original;
  }
  return hits;
})();
