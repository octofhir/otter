(() => {
  const code = String.fromCharCode;
  const input = new Float64Array([255.75, 65537.5, -65535, Infinity, NaN, 55296, -1.5, -0]);
  let sum = 0;
  for (let k = 0; k < 500; k++) {
    for (const n of input) sum += code(n).charCodeAt(0);
  }
  const seen = [];
  const unit = n => ({valueOf() { seen.push(n); return n; }});
  if (sum !== 60544000 || code(unit(65), unit(66)) !== "AB" || seen.join() !== "65,66") throw Error("char codes "+sum);
  return sum;
})();
