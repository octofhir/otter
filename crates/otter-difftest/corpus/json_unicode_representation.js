// Exercise string width, ropes, slices and the well-formed JSON boundary.
(function () {
  const names = ["A", "\u0080", "\u00ff", "\u0100", "東京", "🦦", "\ud800", "\udfff"];
  let fingerprint = 5381;
  function check(text) {
    const encoded = JSON.stringify({ text });
    if (JSON.parse(encoded).text !== text) throw new Error("Unicode round-trip");
    for (let i = 0; i < encoded.length; i++) {
      fingerprint = (Math.imul(fingerprint, 33) ^ encoded.charCodeAt(i)) >>> 0;
    }
  }
  for (let i = 0; i < names.length; i++) {
    const part = names[i];
    check(part);
    check(("prefix" + part.repeat(37) + "suffix").slice(4, -3));
    check(names.join(part) + "\u0000\r\n\t\"\\");
  }
  const gap = "123456789🦦";
  const expected = "{\n123456789\ud83e\"x\": 1\n}";
  if (JSON.stringify({ x: 1 }, null, gap) !== expected ||
      JSON.stringify({ x: 1 }, null, new String(gap)) !== expected) {
    throw new Error("Indentation must contain exactly ten UTF-16 units");
  }
  const lone = "\udc00";
  if (JSON.stringify(new String(lone)) !== JSON.stringify(lone)) throw new Error("Boxed string");
  if (JSON.stringify({ [lone]: 1 }, [new String(lone)]) !== '{"\\udc00":1}') throw new Error("Boxed key");
  const omitted = { keep: 1, "東京": undefined, next: 2 };
  if (JSON.stringify(omitted) !== '{"keep":1,"next":2}') throw new Error("Wide rollback");
  console.log(fingerprint);
})();
