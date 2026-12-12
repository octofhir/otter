// Check the final partial packet, both overflow directions, and a changing step.
(function () {
  function up(i, limit, total, step) {
    while (i < limit) {
      total += step;
      i++;
    }
    return total;
  }
  function down(i, limit, total, step) {
    while (i !== limit) {
      total -= step;
      i--;
    }
    return total;
  }
  function changing(n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) sum += i;
    return sum;
  }
  const results = [];
  for (let n of [20003, 0, 1, 127, 128, 129, 4097]) {
    results.push(up(-3, n - 3, 0, 3), down(n - 3, -3, 0, -7), changing(n));
  }
  for (let step of [0, 1, -1, 0x40000000, -2147483648, 7.5]) {
    results.push(up(0, 41, 2147483607, step), down(41, 0, -2147483608, step));
  }
  let calls = 0;
  const observed = { valueOf() { return ++calls; } };
  results.push(up(0, 7, 0, observed), calls, down(7, 0, 0, observed), calls);
  return JSON.stringify(results);
})()
