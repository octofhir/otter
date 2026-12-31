// The same hot indexed read sees ordinary arrays, byte views and cold keys.
(() => {
  function read(a, k) { return a[k]; }
  const signed = new Int8Array([-128, -1, 127]);
  const backing = new Uint8Array([9, 255, 128, 42]);
  const bytes = backing.subarray(1);
  const clamped = new Uint8ClampedArray([333, -1, 255]);
  const sets = [[-2, 0, 3], signed, bytes, clamped];
  let sum = 0;
  for (let i = 0; i < 48000; ++i) sum += read(sets[i & 3], i % 3);
  if (sum !== 3736000) throw Error("mixed byte loads " + sum);
  bytes.extra = 33;
  let gets = 0;
  const key = {toString() { ++gets; return "extra"; }};
  if (read(bytes, -0) !== 255 || read(bytes, 3) !== undefined ||
      read(bytes, -1) !== undefined || read(bytes, 0.5) !== undefined ||
      read(bytes, key) !== 33 || gets !== 1) throw Error("key fallback");
  const buffer = new ArrayBuffer(4, {maxByteLength: 8});
  const tracking = new Uint8Array(buffer);
  const fixed = new Uint8Array(buffer, 0, 4);
  tracking[3] = 91;
  if (read(tracking, 3) !== 91) throw Error("tracking read");
  buffer.resize(2);
  if (read(fixed, 0) !== undefined || read(tracking, 3) !== undefined) throw Error("resize");
  const moved = backing.buffer.transfer();
  if (read(bytes, 0) !== undefined || read(new Uint8Array(moved), 1) !== 255) throw Error("detach");
  return sum;
})();
