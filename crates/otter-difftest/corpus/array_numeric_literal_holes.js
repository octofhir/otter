"use strict";
function makeNumeric(n) { return [n + 0.25, , n + 1]; }
let mismatch = 0;
for (let i = 0; i < 9000; ++i) {
  const result = makeNumeric(i);
  if (result.length !== 3 || result[0] !== i + 0.25 || result[2] !== i + 1 ||
      Object.hasOwn(result, 1) || result[1] !== undefined) mismatch++;
}
if (mismatch !== 0) throw Error("numeric literal hole mismatches " + mismatch);
console.log("numeric literal holes ok");
