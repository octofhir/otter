// A deep join must preserve both operands and every earlier string alias.
(() => {
  const seed = "012345678901234567890123456789";
  const pieces = ["é", "x", "\uD800", "\uDC00"];
  const expected = [];
  let left = seed;
  let right = seed;
  let oldLeft, oldRight, paired;
  for (let i = 0; i < 800; i++) {
    const unit = pieces[i & 3];
    left = left + unit;
    right = unit + right;
    expected.push(unit);
    if (i === 253) {
      oldLeft = left;
      oldRight = right;
      paired = left + right;
    }
  }
  const prefix = expected.slice(0,254);
  if (oldLeft !== seed + prefix.join("") || oldRight !== prefix.reverse().join("") + seed ||
      paired !== oldLeft + oldRight || left !== seed + expected.join("") ||
      right !== expected.reverse().join("") + seed) throw Error("rope content changed");
  return left.length + right.length + paired.length;
})();
