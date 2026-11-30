function moveBytes(view, position, distance, limit) {
  for (let k = 0; k < limit; ++k, ++position) {
    const byte = view[position - distance];
    if (typeof byte === 'undefined') {
      return -position;
    }
    view[position] = byte;
  }
  return position;
}

function repeatBytes(view, position, distance, limit) {
  for (let k = 0; k < limit; ++k, ++position) {
    view[position] = view[position - distance];
  }
  return position;
}

const data = new Uint8Array(180);
let checksum = 0;
for (let loop = 0; loop < 700; ++loop) {
  const distance = [1, 2, 3, 7, 8, 15, 16, 25, 0, -1, -4][loop % 11];
  const count = [1, 15, 16, 17, 33, 65][loop % 6];
  const start = 36 + (loop % 15);
  for (let i = 0; i < data.length; ++i) data[i] = (i * 5 + loop) & 255;
  const end = repeatBytes(data, start, distance, count);
  if (end !== start + count) throw Error('advance');
  for (let i = start - 2; i < end + 2; ++i) checksum = (checksum * 5 + data[i]) | 0;
  checksum = (checksum + moveBytes(data, 35, distance, count)) | 0;
}
const exact = repeatBytes(data.subarray(3, 71), 61, 2, 17);
const tooFar = moveBytes(data.subarray(3, 71), 59, -19, 18);
console.log(checksum, exact, tooFar, data[78]);
