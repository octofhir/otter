// An indexed UTF-16 unit is exact. A separator can have any length or type.
(function () {
  function replace(text, separator) {
    let out = "";
    for (let i = 0; i < text.length; ++i) {
      const unit = String.fromCharCode(text.charCodeAt(i));
      out += unit === separator ? " " : unit;
    }
    return out;
  }

  function drop(text, separator, prefix) {
    let out = prefix;
    for (let i = 0; i < text.length; ++i) {
      const unit = String.fromCharCode(text.charCodeAt(i));
      out += separator !== unit ? unit : "";
    }
    return out;
  }

  const text = "a|b\0\xff|".repeat(8);
  const expected = "a b\0\xff ".repeat(8);
  const stripped = "ab\0\xff".repeat(8);
  for (let i = 0; i < 96; ++i) {
    if (replace(text, "|") !== expected || drop(text, "|", "") !== stripped)
      throw Error("unit choice");
  }
  // Dropping the first characters can leave the input prefix shared.
  const saved = replace(text, "|");
  if (drop("||xy|z", "|", saved) !== expected + "xyz" || saved !== expected)
    throw Error("mutated prefix");
  for (const sep of ["", "a|", new String("a"), 97, null, "\ud83d\ude00"]) {
    if (replace(text, sep) !== text || drop(text, sep, "") !== text)
      throw Error("non-unit separator");
  }
  if (replace("x\u03bby", "\u03bb") !== "x y" || drop("\ud83d\ude00", "\ud83d", "") !== "\ude00")
    throw Error("UTF-16 boundary");

  const original = String.fromCharCode;
  let calls = 0;
  try {
    String.fromCharCode = () => (++calls === 1 ? "" : "ab");
    if (replace("xy", "") !== " ab" || calls !== 2) throw Error("replaced builtin");
  } finally {
    String.fromCharCode = original;
  }
  return saved.length + calls;
})()
