(() => {
  const prefix = "a".repeat(64);
  const token = /(?=a)(a+?)b/;
  const nested = /(?<=([a-z])(?=(.)))c/;
  const discarded = /^(?:(?=(a)+)b|a+)$/;
  for (let i = 0; i < 24; i++) {
    const suffix = i % 2 ? "\u03bb" : "!";
    const m = token.exec(prefix + suffix + "aab");
    if (!m || m.index !== 65 || m[1] !== "aa") throw Error("repeat boundary");
    if (token.test(prefix + suffix)) throw Error("absent delimiter");
    if (token.exec(prefix + "b")[1] !== prefix) throw Error("stale scan");
    if (nested.exec(suffix + "abc").join("") !== "cbc") throw Error("direction");
    if (discarded.exec(prefix)[1] !== undefined) throw Error("capture escaped");
    if (/^(?=(a|ab))\1c$/.test("abc")) throw Error("assertion was not atomic");
    if (!/^(?!(a)(?!(?=(b))))ab$/.test("ab")) throw Error("negative unwind");
  }
  return prefix.length;
})();
