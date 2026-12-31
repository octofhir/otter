function fresh(input, start) {
  const result = [];
  for (let i = 0, count = input.length; i < count; ++i) {
    result[i] = input[i] | 0;
  }
  return result.slice(start);
}
const source = Array.from({length: 48}, (_, i) => 9 + i);
const longSource = Array.from({length: 1600}, (_, i) => 2 * i);
const resumed = fresh(longSource, 777);
if (resumed.length !== 823 || resumed[0] !== 1554 || resumed.at(-1) !== 3198) {
  throw Error("slice after on-stack replacement");
}
let sum = 0;
for (let i = 0; i < 850; ++i) {
  const start = i % 91 - 30;
  const values = fresh(source, start);
  const position = Math.max(0, start < 0 ? source.length + start : start);
  if (values.length !== Math.max(0, source.length - position) ||
      (values.length && (values[0] !== source[position] || values.at(-1) !== source.at(-1)))) {
    throw Error("private slice bounds and copy");
  }
  if (values.length) values[0] = -99;
  if (source[0] !== 9 || source[1] !== 10) throw Error("private slice aliased its input");
  sum += values.length;
}
const originalSlice = Object.getOwnPropertyDescriptor(Array.prototype, "slice");
let overrides = 0;
Array.prototype.slice = function(start) {
  overrides++;
  return [this[0], start];
};
const overridden = fresh(source, 3);
Object.defineProperty(Array.prototype, "slice", originalSlice);
if (overrides !== 1 || overridden.length !== 2 || overridden[0] !== 9 || overridden[1] !== 3) {
  throw Error("slice callable replacement");
}
const originalSpecies = Object.getOwnPropertyDescriptor(Array, Symbol.species);
let speciesCalls = 0;
Object.defineProperty(Array, Symbol.species, { configurable: true, get() {
  return function Selected(length) {
    speciesCalls++;
    this.requested = length;
  };
} });
const custom = fresh(source, 2);
Object.defineProperty(Array, Symbol.species, originalSpecies);
if (speciesCalls !== 1 || custom.requested !== 46 || custom[0] !== 11 || custom[45] !== 56) {
  throw Error("slice species fallback");
}
function escapedByGetter(input, start) {
  const result = [];
  for (let i = 0, count = input.length; i < count; ++i) result[i] = input[i] | 0;
  return result.slice(start);
}
for (let i = 0; i < 350; ++i) escapedByGetter(source, 3);
let escaped;
Object.defineProperty(Array.prototype, "slice", { configurable: true, get() {
  escaped = this;
  return originalSlice.value;
} });
const isolated = escapedByGetter(source, 3);
Object.defineProperty(Array.prototype, "slice", originalSlice);
if (escaped === isolated || escaped[0] !== 9 || isolated[0] !== 12) {
  throw Error("observable original Array identity");
}
console.log(sum, speciesCalls, isolated.length);
