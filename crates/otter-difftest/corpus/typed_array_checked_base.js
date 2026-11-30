(() => {
  function copy(to, from, n) {
    for (let i = 0; i < n; ++i) to[i] = from[i];
    return to[0];
  }
  const from = new Uint8Array([9, 42, 253, 8]);
  const to = new Uint8Array(2);
  const offset = from.subarray(1, 3);
  for (let i = 0; i < 4000; ++i) {
    if (copy(to, offset, 2) !== 42 || to[1] !== 253) throw Error("fixed offset");
  }
  const sourceBytes = new Uint8Array(293);
  const copied = new Uint8Array(294);
  for (let i = 0; i < sourceBytes.length; ++i) sourceBytes[i] = (i * 17) & 255;
  copied.fill(173);
  copy(copied, sourceBytes, 291);
  for (let i = 0; i < 291; ++i) {
    if (copied[i] !== sourceBytes[i]) throw Error("byte packet copy");
  }
  if (copied[291] !== 173) throw Error("copy wrote past loop limit");
  copy(copied, sourceBytes, 291.5);
  if (copied[291] !== sourceBytes[291] || copied[292] !== 173) throw Error("fractional bound");
  const overlapping = new Uint8Array(281);
  overlapping[0] = 77;
  copy(overlapping.subarray(1), overlapping.subarray(0, 280), 280);
  if (overlapping[1] !== 77 || overlapping[16] !== 77 || overlapping[280] !== 77) {
    throw Error("forward copy observes its earlier writes");
  }
  overlapping.set(sourceBytes.subarray(0, 281));
  copy(overlapping.subarray(0, 280), overlapping.subarray(1), 280);
  if (overlapping[0] !== sourceBytes[1] || overlapping[279] !== sourceBytes[280]) {
    throw Error("copy to a lower overlapping destination");
  }
  const buffer = new ArrayBuffer(4, {maxByteLength: 8});
  const tracking = new Uint8Array(buffer);
  tracking[0] = 87;
  if (copy(to, tracking, 2) !== 87) throw Error("tracking view");
  buffer.resize(0);
  if (copy(to, tracking, 2) !== 0 || to[1] !== 0) throw Error("resized view");
  function observe(view, output, effect) {
    output[0] = view[0];
    effect();
    output[1] = view[0];
  }
  const changing = new Uint8Array([91]);
  let detach = false;
  function effect() { if (detach) changing.buffer.transfer(); }
  for (let i = 0; i < 1000; ++i) observe(changing, to, effect);
  detach = true;
  observe(changing, to, effect);
  if (to[0] !== 91 || to[1] !== 0) throw Error("protector clobbered by call");
  const transferred = from.buffer.transfer();
  if (copy(to, offset, 2) !== 0 || to[1] !== 0) throw Error("detached view");
  if (copy(to, new Uint8Array(transferred, 1, 2), 2) !== 42 || to[1] !== 253) {
    throw Error("fixed view after detach");
  }
  console.log(to[0] + to[1]);
})();
