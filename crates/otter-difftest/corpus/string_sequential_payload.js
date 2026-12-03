// Keep short and large strings live across allocations, including both sides
// of the small-copy lengths and UTF-16 payload alignments.
(function () {
  const lengths = [31, 32, 33, 127, 128, 129, 255, 256, 257];
  for (let length = 0; length <= 25; length++) lengths.push(length);
  const retained = [];
  for (const base of [0x41, 0xa1, 0x4e00, 0x1f400]) {
    let alphabet = "";
    for (let i = 0; i < 13; i++) alphabet += String.fromCodePoint(base + i);
    const width = base > 0xffff ? 2 : 1;
    for (const length of lengths) {
      const text = alphabet.repeat(Math.ceil(length / 13)).slice(0, length * width);
      const quoted = JSON.stringify(text);
      const parsed = JSON.parse(quoted);
      retained.push([base, length, parsed, quoted]);
    }
  }
  let units = 0;
  for (const [base, length, parsed, quoted] of retained) {
    const width = base > 0xffff ? 2 : 1;
    if (parsed.length !== width * length || quoted.length !== width * length + 2 ||
        quoted.charCodeAt(0) !== 34 || quoted.charCodeAt(quoted.length - 1) !== 34) {
      throw new Error("Incorrect length or delimiters");
    }
    for (let i = 0; i < length; i++) {
      const expected = base + i % 13;
      if (parsed.codePointAt(i * width) !== expected || quoted.codePointAt(1 + i * width) !== expected) {
        throw new Error("Incorrect payload at length " + length + " and base " + base);
      }
    }
    units += parsed.length + quoted.length;
  }
  console.log(units);
})();
