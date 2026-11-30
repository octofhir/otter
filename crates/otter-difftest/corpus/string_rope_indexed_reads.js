(() => {
  function unit(s, i) { return s.charCodeAt(i); }
  function point(s, i) { return s.codePointAt(i); }
  function join(left, right) { return left + right; }
  let sum = 0;
  for (let i = 0; i < 2500; ++i) {
    sum += unit("abc", i % 3) + point("abc", i % 3);
    if (join("a", "b") !== "ab") throw Error("string join");
  }
  const prefix = "éabcdefghijklmnopqrstuvwxyz";
  let rope = prefix;
  for (let i = 0; i < 400; ++i) rope += i % 2 ? "b" : "a";
  const extended = rope + "\uD83D" + "\uDE00" + prefix;
  const end = rope.length;
  if (point(extended, end) !== 0x1f600 || unit(extended, end + 1) !== 0xde00 ||
      unit(rope, 31) !== 97 || extended.slice(end - 2, end + 3) !== "ab😀é") {
    throw Error("rope read");
  }
  if (point(extended, -1) !== undefined || !Number.isNaN(unit(extended, extended.length)) ||
      unit(rope, 1.8) !== 97 || join(7, 5) !== 12 || join(7, "5") !== "75") {
    throw Error("cold operand semantics");
  }
  let reverse = prefix;
  for (let i = 0; i < 512; ++i) reverse = (i % 2 ? "yz" : "wx") + reverse;
  const combined = rope + reverse;
  if (reverse.charAt(1) !== "z" || reverse.at(-1) !== "z" || combined["427"] !== "y" ||
      combined.slice(end - 2, end + 6) !== "abyzwxyz") {
    throw Error("deep rope reads");
  }
  function index(s, i) { return s[i]; }
  function classify(s, i) {
    const c = s[i];
    if (c === "a" || c === "b" || c === "é") return c.length;
    return 0;
  }
  const narrowSlice = ("first:" + prefix.repeat(4)).slice(6, 6 + 3 * prefix.length);
  const wideSlice = ("first:" + "abcdefghijklmnopqrstuvwx\u1234z".repeat(4)).slice(6, 6 + 76);
  let letters = 0;
  for (let i = 0; i < 2000; ++i) {
    const at = i % 3;
    if (index(narrowSlice, at) !== prefix[at]) throw Error("Latin-1 slice index");
    letters += classify(narrowSlice, at);
  }

  if (index(wideSlice, 24) !== "\u1234" || index(extended, end) !== "\ud83d" ||
      index(narrowSlice, -0) !== "é" || index(narrowSlice, narrowSlice.length) !== undefined ||
      classify(narrowSlice, "2") !== 1 || index({2: "own"}, 2) !== "own") {
    throw Error("indexed string side exits");
  }
  let getterCalls = 0;
  Object.defineProperty(String.prototype, "304", { configurable: true, get() {
    ++getterCalls;
    return "inherited";
  }});
  if (index("short", 304) !== "inherited" || getterCalls !== 1) {
    throw Error("out-of-range prototype lookup");
  }
  delete String.prototype[304];
  console.log(sum, extended.length, unit(rope, 0), combined.length, letters);
})();
