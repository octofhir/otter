// Keep a registered symbol and a closure alive while replacing dense slabs,
// growing tables and materializing nested dictionary values.
const name = ['pending', 'symbol'].join(':');
const sym = Symbol.for(name);
const store = new Map();
const receiver = {
  [sym]: { label: 'saved' },
  make() { return () => this[sym]; }
};
const read = receiver.make();
const row = [];
for (let i = 0; i < 12; ++i) {
  const entry = JSON.parse('{"index":' + i + ',"nested":[{"value":"ok"}]}');
  row.push(entry);
  store.set(entry, entry.nested[0]);
}
const copy = row.slice(2, 8);
const removed = row.splice(1, 2, ...copy, read(), read());
const repeated = new Array(14).fill(read());
if (Symbol.keyFor(sym) !== name || Symbol.for(name) !== sym ||
    read() !== row[7] || row[8] !== repeated[13] || row[1] !== removed[1] ||
    store.get(removed[0]) !== removed[0].nested[0] ||
    store.get(row[6]) !== copy[5].nested[0]) {
  throw Error('pending root changed identity');
}
console.log(name, sym.description, read().label, row.length, store.size, copy[5].index);
