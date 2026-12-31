// Plain replacements keep their last match even when the subject is reused.
const empty = /(?=(a))/g;
const unicode = /x*/gu;
for (let i = 0; i < 160; i++) {
  empty.lastIndex = 2;
  if ("baa".replace(empty, "") !== "baa" || empty.lastIndex !== 0 ||
      RegExp.leftContext !== "ba" || RegExp.rightContext !== "a" || RegExp.$1 !== "a") {
    throw Error("empty deletion lost RegExp state");
  }
  if ("😀".replace(unicode, "|") !== "|😀|") throw Error("Unicode empty-match advance");
  if ("baa".match(empty).length !== 2 || RegExp.leftContext !== "ba" || RegExp.$1 !== "a") {
    throw Error("global match lost RegExp state");
  }
}

const adjacent = /a/g;
if (("x" + "a".repeat(1536) + "y").replace(adjacent, "") !== "xy" ||
    RegExp.lastMatch !== "a") {
  throw Error("adjacent deletions");
}

const widened = "xy".repeat(96).replace(/x/g, "中");
if (widened !== "中y".repeat(96)) throw Error("replacement edits beyond inline storage");

const subject = ("[" + "é".repeat(26) + "中" + "ÿ".repeat(26) + "]").slice(1, -1);
if (subject.replace(/中/g, "") !== "é".repeat(26) + "ÿ".repeat(26) ||
    "a\uD83D\uDE00b".replace(/(?=.)/gu, "|") !== "|a|\uD83D\uDE00|b" ||
    "zyx".replace(/(y)(x)/, "$2[$1]") !== "zx[y]") {
  throw Error("splice width or template expansion");
}

const oversized = /z/g;
oversized.lastIndex = 3;
let raised = false;
try {
  "z".repeat(8192).replace(oversized, "q".repeat(65537));
} catch (error) {
  raised = error instanceof RangeError;
}
if (!raised || oversized.lastIndex !== 0 || RegExp.lastMatch !== "z") {
  throw Error("oversized replacement did not retain matcher state");
}
console.log("ok:regexp-compact-replacement", widened.length);
