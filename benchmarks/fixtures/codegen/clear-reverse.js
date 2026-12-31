const data = new Uint16Array(65536);

function clear(view) {
  let i = view.length;
  while (--i >= 0) view[i] = 0;
}

function engineKernel() {
  for (let i = 0; i < 24; i++) {
    data[i] = i;
    clear(data);
  }
  return data[0] + data[23] + data[65535];
}
