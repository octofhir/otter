// Trained string sites must still perform ToPrimitive for other operands.
(function () {
  function prefix(value) { return "" + value; }
  function suffix(value) { return value + ""; }
  const parts = ["ab", "cd", "\ud800", "\u0100"];
  for (let i = 0; i < 512; i++) {
    const part = parts[i & 3];
    if (prefix(part) !== part || suffix(part) !== part) throw Error("string identity");
  }
  const hints = [];
  const object = { [Symbol.toPrimitive](hint) { hints.push(hint); return 7; } };
  if (prefix(object) !== "7" || suffix(object) !== "7" ||
      hints.join(",") !== "default,default") throw Error("coercion");
  for (const join of [prefix, suffix]) {
    try { join(Symbol()); } catch (e) { if (e instanceof TypeError) continue; }
    throw Error("symbol concatenation");
  }
  return "concat passed";
})()
