// A dead splice result still observes species, coercions and partial effects.
function replace(array, index, first, second, third) {
  array.splice(index, 1, first, second, third);
}
let checksum = 0;
for (let i = 0; i < 6000; ++i) {
  const array = [1, 2, 3, 4];
  replace(array, 1, 7, 8, 9);
  checksum += array.length + array[1] + array[4];
}
const child = {value: 71};
const objects = [{value: 1}, child, 3];
replace(objects, 0, child, child, child);
if (objects[0] !== child || objects[3] !== child) throw Error('splice roots');
let speciesCalls = 0;
const speciesArray = [1, 2, 3];
speciesArray.constructor = {get [Symbol.species]() {
  ++speciesCalls;
  return function (length) { this.length = length; ++speciesCalls; };
}};
replace(speciesArray, 1, 7, 8, 9);
if (speciesCalls !== 2 || speciesArray.join(',') !== '1,7,8,9,3') {
  throw Error('discarded species');
}
let coercions = 0;
const coercing = [1, 2, 3];
replace(coercing, {valueOf() { ++coercions; return 1; }}, 7, 8, 9);
if (coercions !== 1 || coercing.length !== 5) throw Error('splice coercion');
const generic = {0: 1, 1: 2, length: 2, splice: Array.prototype.splice};
replace(generic, 1, 7, 8, 9);
if (generic.length !== 4 || generic[3] !== 9) throw Error('generic splice');
function used(array) { return array.splice(0, 1, child); }
const original = {value: 19};
const source = [original, 4];
if (used(source)[0] !== original || source[0] !== child) throw Error('live splice result');
let observed = 0;
const abrupt = [1, 2, 3];
abrupt.constructor = {get [Symbol.species]() { ++observed; throw 911; }};
try { replace(abrupt, 1, 7, 8, 9); } catch (error) {
  if (error !== 911) throw error;
}
if (observed !== 1 || abrupt.join(',') !== '1,2,3') throw Error('splice abrupt species');
function literal() { return ['x', 17, true, 'z']; }
function withBounds(array, start, count, value) { array.splice(start, count, value); }
for (let i = 0; i < 300; i++) {
  const a = literal(), b = literal(), inserted = {i};
  withBounds(a, -2.75, 1.875, inserted);
  if (a[2] !== inserted || b[2] !== true || a.length !== b.length) throw Error('literal splice isolation');
}
const limits = [1, 2];
withBounds(limits, -Infinity, Infinity, child);
if (limits.length !== 1 || limits[0] !== child) throw Error('saturated splice bounds');
withBounds(limits, Infinity, NaN, 23);
if (limits.length !== 2 || limits[1] !== 23) throw Error('NaN splice count');
console.log('discard splice', checksum, objects[0].value, speciesCalls, coercions, observed);
