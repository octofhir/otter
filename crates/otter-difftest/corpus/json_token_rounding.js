// JSON's decimal grammar and one-rounding conversion, including inputs
// outside the short significand path and strings spanning UTF-8 boundaries.
(function () {
  let h = 2166136261;
  const words = new DataView(new ArrayBuffer(8));
  const tokens = ["-0", "-0.000", "0.1", "99999999999999.9", "10000000000000.1",
    "9007199254740991", "9007199254740993", "1e-325", "5e-324", "1e309",
    "1.00000000000000011102230246251565404236316680908203125"];
  for (const token of tokens) {
    const value = JSON.parse(token);
    if (!Object.is(value, Number(token))) throw Error(token);
    words.setFloat64(0, value);
    h = Math.imul(h ^ words.getUint32(0), 16777619) ^ words.getUint32(4);
  }
  const result = JSON.parse('{"é":"Л\\n😀","旗":"a\\uD800日","💡":1.25}');
  if (result.é !== "Л\n😀" || result.旗 !== "a\uD800日" || result["💡"] !== 1.25)
    throw Error("UTF-8 / UTF-16");
  for (const invalid of ["0.", "01", "-.2", "1e+", '"x\\u00ø1"']) {
    try { JSON.parse(invalid); } catch (e) { if (e instanceof SyntaxError) continue; }
    throw Error(invalid);
  }
  return h >>> 0;
})()
