// Dense append, changed iterator / next, indexed getters and partial effects.
(() => {
  function gather(a, b) { return [0, ...a, ...b, 7].join(','); }
  let sum = 0;
  for (let i = 0; i < 96; i++) sum += gather([1, 2], [3]).length;
  const events = [];
  const custom = [2];
  custom[Symbol.iterator] = function* () { events.push('iter'); yield 9; };
  const holes = [1, , 3];
  Object.defineProperty(holes, 1, { get() { events.push('get'); return 8; } });
  const first = gather(custom, holes);
  const proto = Object.getPrototypeOf([][Symbol.iterator]());
  const next = proto.next;
  let result;
  try {
    proto.next = function () { return { done: true }; };
    result = gather([1, 2], [3, 4]);
  } finally { proto.next = next; }
  console.log(sum, first, result, events.join('/'), gather([], [5]));
})();

(() => {
  function append(dst, values) { return dst.push(...values); }
  let totals = 0;
  for (let i = 0; i < 112; i++) {
    const row = [];
    totals += append(row, ['a', 2, 3]) + append(row, []);
  }
  const fixed = [];
  Object.defineProperty(fixed, 'length', { writable: false });
  let rejected = false;
  try { append(fixed, []); } catch (e) { rejected = e instanceof TypeError; }
  const alternate = { push(...args) { return args.join('-'); } };
  const events = [];
  const parent = Object.create(Array.prototype);
  Object.defineProperty(parent, '0', { set(v) { events.push(v); } });
  const inherited = [];
  Object.setPrototypeOf(inherited, parent);
  const length = append(inherited, [8, 9]);
  console.log(totals, rejected, append(alternate, ['x', 'y']), length,
    events.join(','), Object.hasOwn(inherited, '0'), inherited[1]);
})();
