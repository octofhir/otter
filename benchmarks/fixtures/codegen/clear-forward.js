const data = new Uint16Array(65539);

function clear(view, end) {
  for (let i = 0; i < end; i++) view[i] = 0;
}

function engineKernel() {
  data[65538] = 99;
  for (let i = 0; i < 24; i++) {
    data[i] = i;
    clear(data, 65537);
  }
  return data[0] + data[23] + data[65536] + data[65538];
}
