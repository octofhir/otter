"use strict";
const expr = /^(prefix)([^#?]{10,})([#?])(tail)?$/g;
function execute(subject) {
  expr.lastIndex = 0;
  return expr.exec(subject);
}
const no = "a nonmatching native subject";
for (let i = 0; i < 14000; ++i) {
  if (execute(no) !== null || expr.lastIndex !== 0) throw Error("warmup miss");
}
if (typeof gc === "function") gc();
const middle = "aaaaabbbbbcccccdddddeeeeefffffggggghhhhhiiiii";
const subject = ["prefix", middle, "#", "tail"].join("");
const found = execute(subject);
if (found.length !== 5 || found[0] !== subject || found[1] !== "prefix" ||
    found[2] !== middle || found[3] !== "#" || found[4] !== "tail" ||
    found.index !== 0 || found.input !== subject || found.groups !== undefined ||
    expr.lastIndex !== subject.length || RegExp.$1 !== "prefix" || RegExp.$2 !== middle) {
  throw Error("cold layout or legacy capture");
}
const wideMiddle = middle + "\u0100";
const wideSubject = ["prefix", wideMiddle, "?"].join("");
const wide = execute(wideSubject);
if (wide[2] !== wideMiddle || wide[4] !== undefined || expr.lastIndex !== wideSubject.length) {
  throw Error("wide or absent capture");
}
const indexed = /^(?<key>[^#]*)(#|$)/d.exec(subject);
if (indexed.groups.key !== subject.slice(0, -5) ||
    indexed.indices.groups.key[1] !== subject.length - 5) throw Error("named indices");
for (let i = 0; i < 220; ++i) {
  if (execute(i & 1 ? wideSubject : subject)[2].length < 30) throw Error("repeat");
}
if (typeof gc === "function") gc();
if (found[2] !== middle || wide[2] !== wideMiddle) throw Error("moved capture backing");
let calls = 0;
const testRe = /^(?:[^#]{16,})(#|$)/;
function probe(v) { return testRe.test(v); }
for (let i = 0; i < 6000; ++i) {
  if (!probe(middle)) throw Error("native test");
}
testRe.exec = () => { ++calls; return null; };
if (probe(middle) || calls !== 1) throw Error("test receiver proof");
console.log("regexp-native-runs-ok");
