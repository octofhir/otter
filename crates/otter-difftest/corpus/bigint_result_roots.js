// Allocate multi-digit results, retain aliases and cross a digit boundary.
(() => {
  const high = 18446744073709551616n;
  const keep = [];
  let value = high - 1n;
  for (let i = 0; i < 32; i++) {
    keep.push(value);
    const next = value + high;
    if (next - value !== high || -(-next) !== next) throw Error("operand moved");
    if (next / high !== BigInt(i + 1)) throw Error("wrong quotient");
    value = next;
  }
  if (typeof gc === "function") gc();
  if (keep[0] !== high - 1n || keep[31] !== value - high) throw Error("lost alias");
  return String(value);
})();
