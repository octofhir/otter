// Keep whole-subject captures of sliced Latin-1 and WTF-16 inputs live
// while the matcher scratch and folded allocation buffer are reused.
const whole = /^((.{9})(.{9}))$/;
const many = new RegExp("^" + "(.)".repeat(18) + "$");
const saved = [];

for (let i = 0; i < 360; ++i) {
  const tail = i & 1 ? "\uD800abcdefgh" : "éabcdefgh";
  const subject = ("[" + "123456789" + tail + "]").slice(1, -1);
  const match = whole.exec(subject);
  if (!match || match[0] !== subject || match[1] !== subject ||
      match[2] !== "123456789" || match[3] !== tail || match.input !== subject ||
      match.index !== 0 || match.groups !== undefined) {
    throw new Error("whole-subject capture " + i);
  }
  const expanded = many.exec(subject);
  if (!expanded || expanded.length !== 19 || expanded[0] !== subject ||
      expanded[10] !== tail[0] || expanded[17] !== "g" || expanded[18] !== "h") {
    throw new Error("captures beyond the inline plan " + i);
  }
  if ((i & 31) === 0) saved.push([match, expanded]);
  if (whole.exec("no match") !== null) throw new Error("stale match");
}

if (typeof gc === "function") gc();
for (const [match, expanded] of saved) {
  if (match[0] !== match.input || match[0] !== expanded[0] ||
      match[3][0] !== expanded[10] || expanded[18] !== "h") {
    throw new Error("retained result after collection");
  }
}
console.log("ok:whole-subject-capture", saved.length);
