// A branch on a signed index says nothing about its lower bound. Reuse
// the upper bound only for the same String, even on slices and ropes.
(function () {
  function scan(s, start) {
    let total = 0;
    for (let i = start; i < s.length; ++i) {
      const unit = s.charCodeAt(i);
      const point = s.codePointAt(i);
      if (i < 0 && (unit === unit || point !== undefined)) throw new Error("negative");
      total = (Math.imul(total, 33) + (unit | 0) + (point | 0)) | 0;
    }
    return total;
  }
  function check(a, b, i) {
    if (i < a.length) return b.charCodeAt(i);
    return -1;
  }
  const latin = "abcdefghijklmnopqrstuvwx".repeat(8);
  const wide = "\ud83d\ude00\ud800x\udc00\u0430".repeat(24);
  let sum = 0;
  for (let j = 0; j < 50; ++j) {
    sum ^= scan(latin, j & 3) + scan(wide, j & 7);
    sum += check(latin, latin, j);
  }
  const results = [sum];
  for (const s of [latin, wide, wide.slice(1, -5), latin.slice(3), latin + wide, ""]) {
    results.push(scan(s, -3), scan(s, s.length), scan(s, 1), check(latin, s, 175));
  }
  return JSON.stringify(results);
})()
