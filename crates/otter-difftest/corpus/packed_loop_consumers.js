function transform(input, trim) {
  const output = [];
  const length = input.length;
  let state = 19;
  for (let i = 0; i < length; i++) {
    const value = input[i];
    output[i] = value ^ state;
    state = (state + (value | 0)) & 255;
  }
  return output.slice(trim);
}
function reference(input, trim) {
  const output = [];
  let state = 19;
  for (const value of input) {
    output.push(value ^ state);
    state = (state + (value | 0)) & 255;
  }
  return output.slice(trim);
}
const packed = Array.from({length: 41}, (_, i) => i * 9 - 51);
const tagged = packed.slice();
tagged[tagged.length - 1] = "12";
const typed = Uint8Array.from(packed);
let total = 0;
for (let i = 0; i < 1000; i++) {
  const input = i < 600 ? packed : i < 850 ? tagged : typed;
  const trim = i & 15;
  const result = transform(input, trim);
  if (result.join(",") !== reference(input, trim).join(",")) throw Error("loop result");
  if (input === tagged && input[40] !== "12") throw Error("source alias");
  total += result.length;
}

let accesses = 0;
const hole = [1, 2, , 4, 5];
Object.defineProperty(Array.prototype, "2", { configurable: true, get() {
  accesses++;
  return 51;
}, set(value) {
  Object.defineProperty(this, "2", { value, writable: true, enumerable: true, configurable: true });
} });
const result = transform(hole, 0);
delete Array.prototype[2];
if (accesses !== 1 || result.join(",") !== reference([1, 2, 51, 4, 5], 0).join(",")) {
  throw Error("hole lookup");
}
function escaping(input, expose) {
  const output = [];
  expose(output);
  for (let i = 0, length = input.length; i < length; ++i) output[i] = input[i] | 0;
  return output.slice(0);
}
if (escaping([8, 9], output => output[3] = 17).join(",") !== "8,9,,17") {
  throw Error("destination exposed before its loop");
}
console.log(total, accesses);
