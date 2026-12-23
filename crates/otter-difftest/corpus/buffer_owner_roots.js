// Alternate wrapper allocations with copies and shared views. Existing
// views must retain the correct owner while the next buffer is allocated.
const owners = [];
for (let i = 0; i < 8; ++i) {
  const local = new ArrayBuffer(16);
  const shared = new SharedArrayBuffer(16);
  const source = new Uint8Array(local);
  const target = new Uint8Array(shared);
  source[3] = 17 + i;
  target.set(source);
  owners.push({ local, shared, source, target, copy: local.slice(2, 8) });
}
let sum = 0;
for (let i = 0; i < owners.length; ++i) {
  const { local, shared, source, target, copy } = owners[i];
  const saved = new Uint8Array(copy)[1];
  new Uint8Array(shared)[3]++;
  if (source.buffer !== local || target.buffer !== shared ||
      saved !== i + 17 || target[3] !== saved + 1 || source[3] !== saved) {
    throw Error('buffer owner changed');
  }
  sum += saved;
}
console.log(owners.length, sum);
