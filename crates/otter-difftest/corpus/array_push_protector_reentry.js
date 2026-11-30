let setterCalls = 0;
let stored;
const descriptor = {
  configurable: true,
  set(value) {
    setterCalls++;
    stored = value;
  },
};

function callback(activate) {
  try {
    if (activate) Object.defineProperty(Array.prototype, "1", descriptor);
  } finally {
    return 0;
  }
}

function append(array, activate, value) {
  callback(activate);
  return array.push(value | 0);
}

let sum = 0;
const dense = [0];
for (let i = 0; i < 450; ++i) {
  dense.length = 1;
  sum += append(dense, false, i);
  if (dense[1] !== i) throw Error("regular append");
}
dense.length = 1;
const length = append(dense, true, 172);
delete Array.prototype[1];
if (length !== 2 || dense.length !== 2 || Object.hasOwn(dense, "1") ||
    setterCalls !== 1 || stored !== 172) {
  throw Error("append after indexed protector invalidation");
}
console.log(sum, length, setterCalls, stored);
