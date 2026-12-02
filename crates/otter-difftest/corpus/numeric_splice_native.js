function expand(array, at, low, high) {
  array.splice(at, 1, 28, low | 0, high | 0);
}
function replace(array, at, low, high) {
  array.splice(at, 3, 28, low | 0, high | 0);
}
function expandPair(array, at, low, high) {
  array.splice(at, 1, low | 0, high | 0);
}
function fixture(size, marker) {
  const array = ["tagged"];
  for (let i = 1; i < size; ++i) array.push(i);
  array.push(marker);
  return array;
}

let checksum = 0;
for (let i = 0; i < 1600; ++i) {
  const size = 13 + (i & 31);
  const marker = { box: 70000 + i };
  const start = 1 + (i % (size - 1));
  const array = fixture(size, marker);
  expand(array, start, i, -i);
  if (array.length !== size + 3 || array[start] !== 28 || array[start + 1] !== i ||
      !Object.is(array[start + 2], (-i | 0)) ||
      (start + 1 < size && array[start + 3] !== start + 1)) {
    throw Error("overlapping numeric splice");
  }
  const trash = [{}, {}, {}];
  if (array[size + 2] !== marker || trash.length !== 3) throw Error("relocated child");
  replace(array, start, i + 1, -i - 1);
  if (array.length !== size + 3 || array[start + 1] !== i + 1 || array[start + 2] !== -i - 1 ||
      array[size + 2].box !== 70000 + i) throw Error("equal-width splice");
  expandPair(array, start, i + 2, 17);
  if (array.length !== size + 4 || array[start] !== i + 2 || array[start + 1] !== 17 ||
      array[size + 3] !== marker) throw Error("one-word shift");
  checksum += array[size + 3].box;
}

let speciesCalls = 0;
const saved = Object.getOwnPropertyDescriptor(Array, Symbol.species);
Object.defineProperty(Array, Symbol.species, { configurable: true, get() {
  speciesCalls++;
  return Array;
} });
const changed = fixture(18, "end");
expand(changed, 8, 4, 6);
replace(changed, 6, 11, 22);
Object.defineProperty(Array, Symbol.species, saved);
if (speciesCalls !== 2 || changed[6] !== 28 || changed[8] !== 22) {
  throw Error("live species proof");
}
let prototypeCalls = 0;
Object.defineProperty(Array.prototype, "4", { configurable: true, get() {
  prototypeCalls++;
  return 99;
}, set(value) {
  Object.defineProperty(this, "4", { value, writable: true, enumerable: true, configurable: true });
} });
const hole = ["tagged", 1, 2, 3, , 5];
expand(hole, 4, 4, 6);
delete Array.prototype[4];
if (prototypeCalls !== 1 || hole[4] !== 28 || hole[7] !== 5) throw Error("prototype splice");
console.log(checksum, speciesCalls, prototypeCalls);
