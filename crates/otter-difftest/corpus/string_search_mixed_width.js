function check(actual, expected) {
  if (actual !== expected) throw new Error(`expected ${expected}, got ${actual}`);
}

const wide = "\u0100café|café|\uD800😀";
const latin = "aéaé";
const rope = "x".repeat(128) + wide + "x".repeat(128);
const wideSlice = wide.slice(1);
const longLatin = "abé".repeat(64);
const wideNeedleView = ("\u0100" + longLatin).slice(1);
const latinSubject = "x" + longLatin + "x";

for (let i = 0; i < 200; ++i) {
  check(wide.indexOf("café", 2), 6);
  check(wide.lastIndexOf("café", 5), 1);
  check(wide.lastIndexOf("café", 6), 6);
  check(wideSlice.indexOf("café", 1), 5);
  check(wide.indexOf("\uD800"), 11);
  check(wide.lastIndexOf("😀"), 12);
  check(wide.indexOf("\uDE00"), 13);
  check(latin.indexOf("\u0100"), -1);
  check(latin.lastIndexOf("a\u0100"), -1);
  check(latin.indexOf("é", 2), 3);
  check(latin.lastIndexOf("é", 2), 1);
  check(latinSubject.indexOf(wideNeedleView), 1);
  check(latinSubject.lastIndexOf(wideNeedleView), 1);
  check(rope.indexOf("x\u0100c"), 127);
  check(rope.lastIndexOf("x\u0100c"), 127);
  check(rope.indexOf("café", 130), 134);
  check(rope.lastIndexOf("", Infinity), rope.length);
  check(rope.indexOf("café", Infinity), -1);
}

console.log("mixed-width string search", rope.length);
