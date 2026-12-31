// An observed length must preserve RegExp state, including on a slow miss.
function lengthAfterDelete(text, pattern) {
  return text.replace(pattern, "").length;
}

function retainResult(text, pattern, out) {
  const result = text.replace(pattern, "");
  const length = result.length;
  out.push(result);
  return length;
}

const words = /([a-z]+)([0-9]*)/g;
const globalText = "a1--bc22---i";
const suffix = /(\s*)$/;
const keeps = [];
let total = 0;
for (let i = 0; i < 1400; i++) {
  words.lastIndex = 7;
  total += lengthAfterDelete(globalText, words);
  if (words.lastIndex !== 0 || RegExp.$1 !== "i" || RegExp.lastMatch !== "i") {
    throw new Error("wrong last global match");
  }
  total += lengthAfterDelete("世界 \t", suffix);
  if (RegExp.$1 !== " \t") throw new Error("wrong wide match");
}

const joined = "a".repeat(1200) + "世界".repeat(1200) + "--b2";
total += lengthAfterDelete(joined, words);
if (RegExp.$1 !== "b" || RegExp.$2 !== "2") throw new Error("wrong last rope match");
if (retainResult(globalText, words, keeps) !== 5 || keeps[0] !== "-----") {
  throw new Error("replacement string escaped incorrectly");
}

const maybeEmpty = /(?:)/gu;
if (lengthAfterDelete("\ud83d\ude00\ud800x", maybeEmpty) !== 4) throw new Error("zero-length Unicode match");
const miss = /nothing/g;
miss.lastIndex = 15;
if (lengthAfterDelete("abc", miss) !== 3 || miss.lastIndex !== 0) throw new Error("global miss");

const saved = RegExp.prototype[Symbol.replace];
let effects = 0;
RegExp.prototype[Symbol.replace] = function () {
  effects++;
  return { get length() { effects++; return 19; } };
};
if (lengthAfterDelete(globalText, words) !== 19 || effects !== 2) throw new Error("replace protocol");
RegExp.prototype[Symbol.replace] = saved;

const fixed = /a/g;
Object.defineProperty(fixed, "lastIndex", {writable: false});
let threw = false;
try { lengthAfterDelete("a", fixed); } catch (error) { threw = error instanceof TypeError; }
if (!threw) throw new Error("readonly lastIndex");
console.log("regexp delete lengths:" + total);
