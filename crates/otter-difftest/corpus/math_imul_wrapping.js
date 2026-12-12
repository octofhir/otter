// Keep both numeric inputs live through the hot call and its coercion exits.
(function () {
  function product(left, right) { return Math.imul(left, right); }
  let value = -1;
  for (let i = 0; i < 512; i++) value = product(value ^ i, 16777619);
  const log = [];
  const operand = (tag, number) => ({
    valueOf() { log.push(tag); return number; },
  });
  const converted = product(operand("left", 0xffffffff), operand("right", -2.5));
  const numeric = [product(0x40000000, 4), product(0x80000000, -1),
                   product(4294967297.5, 3), product(Infinity, -1)];
  try { product(1n, operand("unused", 1)); } catch (error) { log.push(error.name); }
  const original = Math.imul;
  try {
    Math.imul = (a, b) => a - b;
    log.push(product(8, 3));
  } finally { Math.imul = original; }
  return JSON.stringify([value, converted, numeric, log]);
})()
