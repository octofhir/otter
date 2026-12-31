"use strict";
function total(re, input) {
  let sum = 0;
  re.lastIndex = 0;
  const captures = re.exec(input);
  if (captures) {
    for (let i = 0; i < captures.length; i++) {
      const capture = captures[i];
      if (capture) sum += capture.length;
    }
  }
  return sum;
}
let saved;
function escape(re, input) {
  let sum = 0;
  const captures = re.exec(input);
  if (captures) {
    for (let i = 0; i < captures.length; i++) {
      const capture = captures[i];
      if (capture) sum += capture.length;
    }
  }
  saved = captures;
  return sum;
}
function recover(re, input, keep) {
  let sum = 0;
  const captures = re.exec(input);
  if (captures) {
    for (let i = 0; i < captures.length; i++) {
      const capture = captures[i];
      if (capture) sum += capture.length;
    }
  }
  if (keep) saved = captures;
  return sum;
}
const re = /^(a*)(?:(b+)(c*))?(\ud83d\ude00)?$/g;
let sum = 0;
for (let i = 0; i < 2800; i++) {
  const input = i & 3 ? "aabbc" : "bad";
  const found = total(re, input);
  if (found !== (input === "bad" ? 0 : 10)) throw Error("match sum");
  if (re.lastIndex !== (input === "bad" ? 0 : 5)) throw Error("lastIndex");
  sum += found;
}
if (RegExp.$1 !== "aa" || RegExp.$2 !== "bb") throw Error("legacy statics");
if (total(re, "\ud83d\ude00") !== 4 || re.lastIndex !== 2) throw Error("UTF16 units");
if (total(re, "") !== 0 || re.lastIndex !== 0) throw Error("empty captures");
function concatenate(a, b) { return a + b; }
const rope = concatenate("a".repeat(65), "b".repeat(45));
if (total(re, rope) !== 220 || re.lastIndex !== 110 || RegExp.$1.length !== 65) {
  throw Error("moving primitive subject");
}
const indices = /^(?<prefix>a+)(b)?$/d;
if (total(indices, "aa") !== 4) throw Error("named groups and indices");
let conversions = 0;
const object = {toString() {
  conversions++;
  if (typeof gc === "function") gc();
  return "aabbc";
}};
if (total(re, object) !== 10 || conversions !== 1) throw Error("cold coercion replay");
const changed = /a/;
let calls = 0;
changed.exec = function(value) {
  calls++;
  if (value !== "argument") throw Error("argument");
  return ["x", "xyz"];
};
if (total(changed, "argument") !== 4 || calls !== 1) throw Error("overridden exec");
for (let i = 0; i < 640; i++) {
  if (escape(indices, "aa") !== 4 || saved[0] !== "aa" || saved.groups.prefix !== "aa" ||
      saved.indices[0][1] !== 2) throw Error("escaped result");
}
for (let i = 0; i < 960; i++) {
  if (recover(indices, "aa", false) !== 4) throw Error("recover warmup");
}
if (recover(indices, "aa", true) !== 4 || saved.indices[0][1] !== 2 ||
    saved.groups.prefix !== "aa") throw Error("deopt kept result");
if (typeof gc === "function") gc();
if (saved[1] !== "aa") throw Error("escaped capture root");
console.log("regexp-capture-sum-ok:" + sum);
