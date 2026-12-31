// Each selector runs on demand and compares against the original discriminant.
(function () {
  const token = {};
  function select(value, trace) {
    function probe(x) { trace.push(x); return x === "token" ? token : x; }
    switch (value) {
      case -7: return "int";
      case probe((value = "changed", "first")): return "first";
      default: return value;
      case probe("token"): return "object";
      case 0: return "zero";
    }
  }
  const cases = [[-7, "int", 0], ["first", "first", 1], [token, "object", 2],
                 ["-7", "changed", 2], [-0, "zero", 2], [NaN, "changed", 2]];
  for (let i = 0; i < 360; i++) {
    const [value, result, count] = cases[i % cases.length];
    const trace = [];
    if (select(value, trace) !== result || trace.length !== count ||
        (count && trace[0] !== "first") || (count === 2 && trace[1] !== "token"))
      throw Error("selector order");
  }
  function numeric(value) {
    let result = "";
    switch (value) {
      case 91: result += "A";
      case -7: return result + "B";
      default: return "miss";
      case 4: case 8: case 12: case 16: case 20: case 24:
      case 28: case 32: case 36: case 40: return "step";
      case 91: return "duplicate";
      case 0: return "zero";
    }
  }
  const opaque = { valueOf() { throw Error("coerced discriminant"); } };
  for (const value of [4.5, NaN, Infinity, "4", 4n, Symbol(), opaque]) {
    if (numeric(value) !== "miss") throw Error("strict selection");
  }
  for (let i = 0; i < 360; i++) {
    if (numeric(91) !== "AB" || numeric(-7) !== "B" ||
        numeric(-0) !== "zero" || numeric(4 + 4 * (i % 10)) !== "step")
      throw Error("numeric fallthrough");
  }
  return "switch selectors passed";
})()
