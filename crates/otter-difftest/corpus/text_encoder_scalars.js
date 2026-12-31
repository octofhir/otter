// Each destination is a subview with sentinels on either side. No UTF-8
// sequence may be split, including a scalar made from a surrogate pair.
(function () {
  const e = new TextEncoder();
  const text = "aé𐀀\uD800z\uDC00";
  const expected = [97, 195, 169, 240, 144, 128, 128, 239, 191, 189, 122, 239, 191, 189];
  const boundaries = [[0,0],[1,1],[2,3],[4,7],[5,10],[6,11],[7,14]];
  const full = e.encode(text);
  if (!(full instanceof Uint8Array) || full.join() !== expected.join()) throw Error("UTF-8");
  if (e.encode().length || e.encode(undefined).length) throw Error("default");
  for (let capacity = 0; capacity <= 15; capacity++) {
    const bytes = new Uint8Array(capacity + 2).fill(255);
    const part = bytes.subarray(1, 1 + capacity);
    let conversions = 0;
    const result = e.encodeInto({toString() { conversions++; return text; }}, part);
    const [read, written] = boundaries.filter(entry => entry[1] <= capacity).pop();
    if (conversions !== 1 || result.read !== read || result.written !== written) throw Error("counts");
    for (let i = 0; i < bytes.length; i++) {
      if (bytes[i] !== (i > 0 && i <= written ? expected[i - 1] : 255)) throw Error("destination");
    }
  }
  for (const dest of [new Uint16Array(16), new Uint8ClampedArray(16), {}]) {
    let rejected = false;
    try { e.encodeInto("hello", dest); } catch (error) { rejected = error instanceof TypeError; }
    if (!rejected) throw Error("destination brand");
  }
  const sentinel = {};
  const throwing = {toString() { throw sentinel; }};
  for (const invoke of [() => e.encode(throwing), () => e.encodeInto(throwing, {})]) {
    let caught;
    try { invoke(); } catch (e) { caught = e; }
    if (caught !== sentinel) throw Error("coercion order or identity");
  }
  return full.join();
})()
