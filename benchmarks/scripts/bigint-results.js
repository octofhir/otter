// One multi-digit addition and one unary result per iteration.
function engineKernel() {
  const delta = 18446744073709551617n;
  let value = 0n;
  for (let i = 0; i < 100000; i++) {
    value = value + delta;
    value++;
  }
  return String(value);
}
