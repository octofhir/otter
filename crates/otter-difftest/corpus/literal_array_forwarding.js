let callbackCount = 0;
const boxed = { valueOf() { callbackCount++; return 29; } };

function combine(a) {
  return ((a[0] << 24) + (a[1] << 16) + (a[2] << 8) + a[3]) | 0;
}

function checksum(data) {
  let result = 0;
  for (let i = 0; i < data.length; i += 4) {
    result = (result + combine([data[i], data[i + 1], data[i + 2], data[i + 3]])) | 0;
  }
  return result;
}

const input = Array.from({ length: 64 }, (_, i) => i - 16);
let result = 0;
for (let i = 0; i < 1300; i++) result ^= checksum(input);
input[27] = boxed;
console.log(result, checksum(input), callbackCount);

function readsAfterStore(x) {
  const array = [x, x];
  array[1] = x + 9;
  return array[1];
}

function readsThroughLoop(x) {
  const array = [x, x];
  let sum = 0;
  for (let i = 0; i < 4; i++) {
    sum += array[0];
    array[0] = 7;
  }
  return sum;
}

function readsThroughAlias(x) {
  const array = [x, x];
  const alias = array;
  Object.defineProperty(alias, '0', { get() { return this[1] + 12; } });
  return array[0];
}

let mutations = 0;
for (let i = 0; i < 650; i++) {
  mutations += readsAfterStore(i) + readsThroughLoop(i) + readsThroughAlias(i);
}
console.log(mutations);
