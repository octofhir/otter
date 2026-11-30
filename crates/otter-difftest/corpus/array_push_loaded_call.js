// Loaded push callables preserve evaluated arguments and live receiver state.
function append(array, box) { return array.push(box.value); }
function unchanged(array) { return array.push(); }
let count = 0;
let array = [];
for (let i = 0; i < 6000; ++i) {
  if (i % 20 === 0) array = [];
  count += append(array, {value: i});
  const length = array.length;
  if (unchanged(array) !== length || array.length !== length) throw Error('push without argument');
}
const child = {value: 91};
const holder = [];
append(holder, {value: child});
for (let i = 0; i < 100; ++i) append([], {value: {value: i}});
if (holder[0] !== child || holder[0].value !== 91) throw Error('push root');
const overridden = [];
overridden.push = function (value) { return value + 200; };
console.log('loaded push', count, append(overridden, {value: 7}));
const frozen = Object.freeze([]);
let threw = false;
try { append(frozen, {value: 1}); } catch (error) { threw = error instanceof TypeError; }
if (!threw) throw Error('push frozen');
let calls = 0;
const ordered = [];
const argument = {get value() {
  ++calls;
  ordered.push = function () { throw Error('late method'); };
  return 17;
}};
if (append(ordered, argument) !== 1 || ordered[0] !== 17 || calls !== 1) {
  throw Error('push evaluated callable');
}
let writes = 0;
const prototype = Object.create(Array.prototype);
Object.defineProperty(prototype, '0', {set(value) { writes += value; }});
const inherited = [];
Object.setPrototypeOf(inherited, prototype);
append(inherited, {value: 3});
if (writes !== 3 || inherited.length !== 1 || Object.hasOwn(inherited, '0')) {
  throw Error('push inherited setter');
}
console.log('push effects', holder[0].value, calls, writes, threw);
