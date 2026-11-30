(() => {
  function visit(source, destination, start, end) {
    let sum = 0;
    for (let i = start; i < end; ++i) {
      const value = source[i];
      destination[i] = value;
      sum = (sum + (value | 0)) | 0;
    }
    return sum;
  }
  for (let j = 0; j < 800; ++j) {
    const result = [];
    if (visit(j % 2 ? [1, 2, 3] : [4, , 2], result, 0, 3) !== 6 ||
        result.length !== 3) throw Error("keyed array");
  }
  const source = [3, 7];
  const output = [];
  source[-1] = 11;
  if (visit(source, output, -1, 2) !== 21 || output[-1] !== 11 || output.length !== 2) {
    throw Error("negative index becomes a named key");
  }
  let calls = 0;
  const receiver = { get 0() { ++calls; return 6; }, 1: 8 };
  const target = { set 0(value) { calls += value; } };
  if (visit(receiver, target, 0, 2) !== 14 || target[1] !== 8 || calls !== 7) {
    throw Error("named fallback completes exactly once");
  }
  const bytes = new Uint8Array(2);
  if (visit("17", bytes, 0, 2) !== 8 || bytes[0] !== 1 || bytes[1] !== 7) {
    throw Error("string and typed view fallback");
  }
  function put(destination, index, value) {
    destination[index | 0] = (value << 1) | 1;
  }
  for (let j = 0; j < 800; ++j) {
    const array = j % 2 ? [1, 2] : [3, "keep"];
    for (let i = 2; i < 28; ++i) put(array, i, -i);
    put(array, 0, 2147483647);
    if (array[0] !== -1 || array.length !== 28 || array[27] !== -53 ||
        array[1] !== (j % 2 ? 2 : "keep")) throw Error("packed and tagged append");
  }
  const holey = [1, , 3];
  put(holey, 1, -256);
  if (holey[1] !== -511 || holey[2] !== 3) throw Error("numeric hole fill");
  let observed;
  const object = { set [-1](value) { observed = value; } };
  put(object, -1, 19);
  if (observed !== 39) throw Error("named setter receives a boxed number");
  const clamped = new Uint8ClampedArray(3);
  const doubles = new Float64Array(3);
  put(clamped, 0, -11);
  put(clamped, 1, 219);
  put(clamped, 2, 12);
  put(doubles, 0, -11);
  if (clamped.join(",") !== "0,255,25" || doubles[0] !== -21) {
    throw Error("typed conversions from raw int32");
  }
  console.log(calls, output[-1], bytes[1]);
})();
