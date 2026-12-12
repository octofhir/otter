// The loaded value remains live across the right operand and a field widening.
(function () {
  const left = {};
  const right = {};
  const holder = { token: left };
  function classify(record, token) {
    if (record.token === token) return 1;
    if (record.token !== right) return 2;
    return 3;
  }
  let total = 0;
  for (let i = 0; i < 480; i++) {
    holder.token = i % 3 ? left : right;
    total += classify(holder, left);
  }
  const results = [];
  for (const [stored, expected] of [[null, null], [undefined, undefined],
                                    [right, left], [NaN, NaN], [-0, 0],
                                    ["field".repeat(3), ["field", "field", "field"].join("")],
                                    [1234567890123456789n, BigInt("1234567890123456789")]]) {
    holder.token = stored;
    results.push(classify(holder, expected));
  }
  let reads = 0;
  holder.token = left;
  function replace() { reads++; holder.token = "next"; return left; }
  if (holder.token === replace()) results.push(reads);
  return JSON.stringify([total, results, holder.token]);
})()
