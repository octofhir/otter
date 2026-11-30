// Warm literal comparisons and Latin-1 unit joins, then keep earlier rope
// aliases live through compaction in both directions.
(() => {
  function classify(value) {
    if (value === "") return 1;
    if ("é" === value) return 2;
    if (value === "ab") return 3;
    if (value === "abc") return 4;
    if ("abcd" === value) return 5;
    if (value === "a\0cdefé") return 6;
    if (value !== "0123456789abcdef") return 0;
    return 7;
  }
  const values = ["", "é", "ab", "abc", "abcd", "a\0cdefé",
                  "0123456789abcdef", undefined, 0, "a\0cdefx",
                  new String("ab"), "0123456789abcdeg"];
  for (let i = 0; i < 300; ++i) {
    for (let j = 0; j < values.length; ++j) {
      const expected = j < 7 ? j + 1 : 0;
      if (classify(values[j]) !== expected) throw Error("literal " + j);
    }
  }
  const prefix = "retained prefix with a lone surrogate \uD800";
  let left = prefix;
  let right = prefix;
  const chars = [];
  let aliasLeft, aliasRight;
  for (let i = 0; i < 1200; ++i) {
    const code = (i * 17) & 255;
    left = left + String.fromCharCode(code);
    right = String.fromCharCode(code) + right;
    chars.push(String.fromCharCode(code));
    if (i === 253) {
      aliasLeft = left;
      aliasRight = right;
    }
  }
  const original = chars.slice(0, 254);
  if (left !== prefix + chars.join("") ||
      right !== chars.reverse().join("") + prefix ||
      aliasLeft !== prefix + original.join("") ||
      aliasRight !== original.reverse().join("") + prefix) {
    throw Error("unit concatenation changed a rope");
  }
  function append(base, value) { return base + String.fromCharCode(value & 255); }
  let shared = "012345678901234567890123456789";
  for (let step = 0; step < 280; ++step) shared = append(shared, 97);
  const earlier = shared;
  const keyed = { [earlier]: 123 };
  for (let step = 0; step < 400; ++step) shared = append(shared, 98);
  const fork = append(append(earlier, 0), 233);
  if (earlier.length !== 310 || keyed[earlier] !== 123 || keyed[shared] !== undefined ||
      earlier.slice(-3) !== "aaa" || shared.slice(308, 313) !== "aabbb" ||
      fork.length !== 312 || fork.charCodeAt(310) !== 0 || fork.slice(-1) !== "é" ||
      fork.slice(306, 311) !== "aaaa\0" || earlier + "\0é" !== fork) {
    throw Error("aliased and forked append tails");
  }
  function finish(base, count) {
    for (let i = 0; i < count; ++i) base += String.fromCharCode(113 + (i & 3));
    return base;
  }
  function keepPrevious(base, count) {
    let previous = base;
    for (let i = 0; i < count; ++i) {
      previous = base;
      base += String.fromCharCode(113 + (i & 3));
    }
    return [previous, base];
  }
  const sequence = "qrst".repeat(256);
  const finished = finish(earlier, sequence.length);
  const [previous, final] = keepPrevious(earlier, sequence.length);
  if (finished !== earlier + sequence || final !== finished ||
      previous.length !== finished.length - 1 || previous + "t" !== finished ||
      earlier.slice(-3) !== "aaa") {
    throw Error("private loop accumulator and its aliases");
  }
  function bytes(word) {
    return String.fromCharCode(word >>> 24, (word >>> 16) & 255, (word >>> 8) & 255, word & 255);
  }
  function packet(word) {
    return String.fromCharCode((word >>> 24) & 255, (word >>> 16) & 255,
                               (word >>> 8) & 255, word & 255);
  }
  let packed = earlier;
  for (let step = 0; step < 1100; ++step) {
    packed += packet(0xff0000e9 | ((step & 255) << 8));
    if (bytes(0x7f0000e9) !== "\x7f\0\0é") throw Error("numeric byte arguments");
  }
  if (packed.length !== earlier.length + 4400 ||
      packed.slice(earlier.length, earlier.length + 8) !== "ÿ\0\0éÿ\0\x01é" ||
      packed.slice(-4) !== "ÿ\0Ké" || earlier.slice(-3) !== "aaa") {
    throw Error("packed append changes code-unit order");
  }
  // The append is followed by a diamond before the latch. Every
  // switch arm can retain the original input, never the private result.
  function encode(base, flags, inspect) {
    for (let i = 0, word = 0; i < flags.length; ++i) {
      base += String.fromCharCode((word >>> 24) & 255, (word >>> 16) & 255,
                                  (word >>> 8) & 255, word & 255);
      if (flags[i]) word += 0x10101;
      else word += inspect(i);
    }
    return base;
  }
  const flags = Array.from({length: 91}, (_, i) => i % 3 !== 0);
  const increment = i => (i & 7) + 1;
  let expectedPacketTail = "";
  for (let i = 0, word = 0; i < flags.length; ++i) {
    expectedPacketTail += packet(word);
    word += flags[i] ? 0x10101 : increment(i);
  }
  for (let i = 0; i < 100; ++i) {
    if (encode(earlier, flags, increment) !== earlier + expectedPacketTail)
      throw Error("branching packet append");
  }
  function leaveOld(base, flags) {
    for (let i = 0; i < flags.length; ++i) {
      const old = base;
      base += String.fromCharCode(97, 98, 99);
      if (flags[i]) return old;
    }
    return base;
  }
  if (leaveOld(earlier, Array.from({length: 90}, (_, i) => i === 89)) !==
      earlier + "abc".repeat(89)) throw Error("exit observed older packet prefix");
  const argumentOrder = [];
  if (String.fromCharCode({ valueOf() { argumentOrder.push(1); return 0x161; } },
                          { valueOf() { argumentOrder.push(2); return 0xe9; } }) !== "šé" ||
      argumentOrder.join("") !== "12") {
    throw Error("fromCharCode coercion order");
  }
  console.log(left.length + right.length);
})();
