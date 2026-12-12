// A successful test replaces all legacy captures. A miss changes only the
// stateful lastIndex, including when the next subject is a wide string.
(function () {
  const words = /^(?:for|while|with)$/gy;
  function test(text) { return words.test(text); }
  for (let i = 0; i < 512; i++) {
    const word = i & 1 ? "for" : "while";
    /(old)/.exec("old");
    if (test("absent") || RegExp.$1 !== "old") throw Error("miss changed captures");
    if (!test(word) || words.lastIndex !== word.length ||
        RegExp.lastMatch !== word || RegExp.$1 !== "") throw Error("hit state");
    if (test(word) || words.lastIndex !== 0 || RegExp.lastMatch !== word)
      throw Error("sticky restart");
    if (test("\u0100") || words.lastIndex !== 0) throw Error("wide subject");
  }
  words.exec = () => null;
  if (test("for")) throw Error("own exec");
  return "whole literal test passed";
})()
