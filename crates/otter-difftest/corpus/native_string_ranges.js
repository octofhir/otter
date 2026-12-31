function substring(source, from, to) { return source.substring(from, to); }
function slice(source, from, to) { return source.slice(from, to); }

const text = "0123456789abcdefghijABCDEFGHIJ!@#$%^&*()abcdefghijklmnopqrstuvwxyz";
const wide = text + "\u03bb\ud800\u03c9";
let sum = 0;
const keep = [];
for (let i = 0; i < 480; ++i) {
  const from = i & 7;
  const end = from + 28 + (i & 3);
  const source = JSON.parse(JSON.stringify(text));
  const view = substring(source, from, end);
  const expected = text.substring(from, end);
  if (view !== expected || view.charCodeAt(0) !== text.charCodeAt(from)) {
    throw Error("sequential parent view");
  }
  const nested = substring(view, 2, view.length - 1);
  if (nested !== text.slice(from + 2, end - 1)) throw Error("collapsed view");
  if (slice(source, -9, -1) !== text.slice(-9, -1) ||
      substring(source, end, from) !== expected ||
      substring(source, 0, source.length) !== text ||
      slice(source, end, from) !== "") {
    throw Error("range arithmetic");
  }
  if ((i & 15) === 0) keep.push([view, nested, from, end]);
  sum += nested.length;
}

if (typeof gc === "function") gc();
for (const [view, nested, from, end] of keep) {
  if (view !== text.slice(from, end) || nested !== text.slice(from + 2, end - 1)) {
    throw Error("view and parent after moving collection");
  }
}
if (substring(wide, text.length, wide.length) !== "\u03bb\ud800\u03c9" ||
    slice(wide, -1) !== "\u03c9" ||
    substring(wide, -4, 5) !== "01234" ||
    substring(wide, 2.9, 6.5) !== "2345" ||
    slice(wide, NaN, Infinity) !== wide) {
  throw Error("cold representation or coercion");
}
const rope = text.repeat(76) + wide.repeat(21);
if (slice(rope, 0) !== rope || substring(rope, 4, 4) !== "") {
  throw Error("whole or empty rope");
}
let calls = 0;
const bound = { valueOf() { ++calls; return 1; }};
if (substring(text, bound, 3) !== "12" || calls !== 1) {
  throw Error("observable argument coercion");
}
const original = String.prototype.substring;
String.prototype.substring = function () { return "patched"; };
if (substring(text, 1, 2) !== "patched") throw Error("native identity guard");
String.prototype.substring = original;
if (substring(text, 1, 2) !== "1") throw Error("restored builtin");
console.log("native-string-ranges:" + sum + ":" + keep.length);
