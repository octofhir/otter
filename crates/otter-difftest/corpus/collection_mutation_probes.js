// Interleaved reads, insertion order, growth, identity and changed methods.
function update(map, set, key, n) {
  const a = map.get(key);
  const d = map.delete(key);
  if (map.has(key)) throw new Error('delete');
  const self = map.set(key, n);
  const e = set.delete(key);
  if (set.has(key)) throw new Error('set delete');
  const setSelf = set.add(key);
  if (self !== map || setSelf !== set || map.get(key) !== n || !set.has(key)) throw new Error('insert');
  return (d ? 1 : 0) + (e ? 2 : 0) + (a || 0);
}
const map = new Map(), set = new Set();
const keys = [NaN, null, undefined, 'x'.repeat(40), Symbol('x'), {}, [], 2n, 3, 4, 5];
let sum = 0;
for (let i = 0; i < 1600; ++i) sum += update(map, set, keys[i % keys.length], i);
const iter = map.keys();
iter.next();
for (const key of keys.slice(0, 3)) update(map, set, key, 1);
let seen = [...iter].length;
const saved = map.set;
map.set = function(k, v) { saved.call(this, k, v); seen++; return this; };
sum += update(map, set, null, 9);
console.log(sum, seen, map.size, set.size, map.get(null));
for (const table of [new Map([[-0, 1]]), new Map().set(-0, 2), new Set([-0]), new Set().add(-0)]) {
  if (!table.has(-0) || !table.has(0) || !Object.is(table.keys().next().value, +0)) throw Error('signed zero key');
}
