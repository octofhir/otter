function clamp(value, low, high) {
  if (value === undefined) value = 5;
  if (low === undefined) low = -5;
  if (high === undefined) high = 10;
  return value < low ? low : value > high ? high : value;
}
function step(a, b) {
  const n = a * b;
  return clamp(n + b, -b, b) + (n != null ? 1 : 100) + (n ?? 100);
}
function check(result, message) {
  if (!result) throw Error(message);
}
let sum = 0;
for (let i = 0; i < 14000; ++i) {
  sum += step((i & 3) * 0.5, 2.5);
}
check(sum === 75250, "number inputs");
check(clamp() === 5 && clamp(15, undefined, undefined) === 10, "missing arguments");
check(Object.is(clamp(-0, -5, 10), -0), "negative zero");
check(Number.isNaN(step(NaN, 2.5)), "NaN");
check(step(1, 2) === 5 && step(2, 3) === 10, "integer and double values");
check((() => { const x = 3.5; return x !== undefined && typeof x === "number"; })(), "strict comparison");
console.log("ok:numeric-defaults", sum);
