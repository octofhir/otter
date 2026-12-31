// Keep the numeric tag through flag updates, including the sign bit. Change the
// field type after tier-up so the same sites must also perform JS coercion.
function setSign(row) {
  return row.flags = row.flags | -2147483648;
}
function clearSign(row) {
  return row.flags = 2147483647 & row.flags;
}
function sumAndSet(row) {
  const previous = row.flags;
  row.flags = previous | 4;
  return previous + row.flags;
}
const row = { flags: 3 };
let check = 0;
for (let i = 0; i < 3000; i++) {
  check += setSign(row) + clearSign(row) + sumAndSet(row);
}
console.log(check, row.flags);
let calls = 0;
row.flags = { valueOf() { calls++; row.flags = 0.5; return 17; } };
console.log(setSign(row), row.flags, calls);
row.flags = -2.5;
console.log(clearSign(row), row.flags);
