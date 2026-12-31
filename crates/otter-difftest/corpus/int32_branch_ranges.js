"use strict";

let rejects = 0;
function decode(words, slot, bits) {
  const used = words[slot] >> 16;
  if (bits === 0 || bits < used || used === 0) {
    rejects++;
    return -71;
  }
  return bits - used;
}
let compared = 0;
function withEffect(words, slot, bits) {
  const used = words[slot] >> 16;
  if (bits === 0 || (compared++, bits < used) || used === 0) return -71;
  return bits - used;
}
function unsigned(value, shift) {
  const result = (value & 31) >>> shift;
  return result === 0 ? 253 : result;
}

const words = new Uint32Array([1 << 16, 2 << 16, 0, 32767 << 16]);
let checksum = 0;
for (let i = 0; i < 2500; ++i) {
  const slot = i & 1;
  checksum += decode(words, slot, 10);
  checksum += withEffect(words, slot, 10);
  checksum += unsigned(16 | slot, 1 + slot);
}
if (checksum !== 57500 || rejects !== 0 || compared !== 2500) throw Error("warm result " + checksum);
if (decode(words, 0, 0) !== -71 || decode(words, 2, 19) !== -71 ||
    decode(words, 3, -2147483648) !== -71 || decode(words, 3, 2147483647) !== 2147450880) {
  throw Error("bounded arithmetic");
}
words[0] = 0xffff0000;
if (decode(words, 0, 0) !== -71 || decode(words, 0, 2147483647) !== 2147483648 ||
    decode(words, 0, -1) !== 0 || rejects !== 4) {
  throw Error("signed result outside the specialized Uint32 load");
}
if (withEffect(words, 0, 0) !== -71 || compared !== 2500) throw Error("short-circuit effects");
if (unsigned(16, 5) !== 253 || unsigned(16, 0) !== 16) throw Error("dynamic unsigned shift");
console.log("int32-branch-ranges-ok");
