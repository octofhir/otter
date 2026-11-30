function assert(ok, label) { if (!ok) throw Error(label); }
const kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, Float32Array, Float64Array];
let digest = 0;
for (const C of kinds) {
  for (let repeat = 0; repeat < 80; repeat++) {
    const source = new C([1, 2, 3, 4, 5, 6]);
    const view = new C(source.buffer, C.BYTES_PER_ELEMENT, 4);
    const copy = new C(view);
    assert(copy.length === 4 && copy[0] === 2 && copy[3] === 5, 'offset copy');
    assert(copy.buffer !== source.buffer && copy.byteOffset === 0, 'independent storage');
    source[1] = 99;
    assert(copy[0] === 2, 'no alias');
    digest += copy[repeat % 4];
  }
}
for (const C of [BigInt64Array, BigUint64Array]) {
  const source = new C([1n, 2n, 0xffffffffffffffffn]);
  const copy = new C(source);
  assert(copy[2] === source[2] && copy.buffer !== source.buffer, 'BigInt copy');
}
// A typed-array source ignores its iterator and copies floating point bits.
const floats = new Float64Array(2);
const bits = new Uint32Array(floats.buffer);
bits[0] = 0x12345678; bits[1] = 0x7ff81234; bits[2] = 0; bits[3] = 0x80000000;
floats[Symbol.iterator] = function () { throw Error('iterator read'); };
const clone = new Float64Array(floats);
const clonedBits = new Uint32Array(clone.buffer);
assert(clonedBits[0] === bits[0] && clonedBits[1] === bits[1] && clonedBits[3] === bits[3], 'exact floating bits');
const floats32 = new Float32Array(2);
const bits32 = new Uint32Array(floats32.buffer);
bits32[0] = 0x7fc12345; bits32[1] = 0x80000000;
const clone32 = new Float32Array(floats32);
const clonedBits32 = new Uint32Array(clone32.buffer);
assert(clonedBits32[0] === bits32[0] && clonedBits32[1] === bits32[1], 'exact float32 bits');
const buffer = new ArrayBuffer(12, {maxByteLength: 24});
const tracking = new Uint16Array(buffer, 2);
tracking[0] = 17; tracking[1] = 31;
let fixedCopy = new Uint16Array(tracking);
assert(fixedCopy.length === 5 && fixedCopy[1] === 31 && !fixedCopy.buffer.resizable, 'tracking source');
buffer.resize(6);
fixedCopy = new Uint16Array(tracking);
assert(fixedCopy.length === 2 && fixedCopy[1] === 31, 'shrunk source');
const fixed = new Uint16Array(buffer, 2, 2);
buffer.resize(2);
let rejected = false;
try { new Uint16Array(fixed); } catch (e) { rejected = e instanceof TypeError; }
assert(rejected, 'out of bounds source');
const detached = new Uint8Array(3);
detached.buffer.transfer();
rejected = false;
try { new Uint8Array(detached); } catch (e) { rejected = e instanceof TypeError; }
assert(rejected, 'detached source');
const sharedBuffer = new SharedArrayBuffer(8, {maxByteLength: 16});
const shared = new Uint16Array(sharedBuffer, 2);
shared[0] = 7; sharedBuffer.grow(12);
const sharedCopy = new Uint16Array(shared);
assert(sharedCopy.length === 5 && sharedCopy[0] === 7 && !(sharedCopy.buffer instanceof SharedArrayBuffer), 'shared copy');
assert(new Uint8Array(new Uint16Array([258]))[0] === 2, 'cross kind coercion');
console.log('typed array copies', digest);
