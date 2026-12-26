// One computed read site must handle dense hits and observable misses.
function read(array, key) {
  return array[key];
}
function exerciseDenseRead() {
  const token = {id: 42};
  const values = [1, 2, 3];
  let sum = 0;
  for (let i = 0; i < 2048; ++i) sum += read(values, i & 1);
  if (sum !== 3072) throw new Error("dense sum");
  values[0] = token;
  if (read(values, 0) !== token) throw new Error("tagged element");
  let calls = 0;
  const parent = {
    get 1() {
      if (this !== values) throw new Error("wrong receiver");
      ++calls;
      return token;
    }
  };
  Object.setPrototypeOf(values, parent);
  if (read(values, 1) !== 2 || calls !== 0) throw new Error("own element");
  delete values[1];
  if (read(values, 1) !== token || calls !== 1) throw new Error("hole");
  Object.defineProperty(values, 2, {get() { ++calls; throw token; }});
  try {
    read(values, 2);
    throw new Error("missing throw");
  } catch (error) {
    if (error !== token || calls !== 2) throw error;
  }
  values[-1] = 7;
  if (read(values, -1) !== 7 || read(values, 3) !== undefined)
    throw new Error("index bounds");
  console.log(sum, calls, read(values, "0").id);
}
exerciseDenseRead();
