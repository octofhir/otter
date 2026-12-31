// Warm a shared iterator site, then change live length, element layout and protocol.
function collect(list, visit) {
  let result = '';
  for (const value of list) {
    result += value + ',';
    if (visit && visit(value)) break;
  }
  return result;
}
function expect(actual, wanted) { if (actual !== wanted) throw Error(actual + ' != ' + wanted); }
for (let i = 0; i < 160; ++i) expect(collect([1,2,3]), '1,2,3,');
let a = [1,2,3];
expect(collect(a, v => { if (v === 1) a.length = 1; }), '1,');
a = [1];
expect(collect(a, v => { if (v === 1) a.push(2,3); }), '1,2,3,');
let gets = 0;
const p = Object.create(Array.prototype);
Object.defineProperty(p, '1', {get() { ++gets; return 8; }});
a = [1,,3]; Object.setPrototypeOf(a, p);
expect(collect(a), '1,8,3,'); expect(gets, 1);
a = [1,2,3];
expect(collect(a, v => { if (v === 1) a[1] = 's'; }), '1,s,3,');
const ip = Object.getPrototypeOf([][Symbol.iterator]());
const saved = ip.next;
try {
  expect(collect([1,2], v => { if (v === 1) ip.next = () => { throw Error('late next'); }; }), '1,2,');
} finally { ip.next = saved; }
a = [1,2,3];
let closed = 0;
try {
  expect(collect(a, () => {
    ip.return = function() { closed += this.next().value; return {}; };
    return true;
  }), '1,');
} finally { delete ip.return; }
expect(closed, 2);
a[Symbol.iterator] = function* () { yield 7; yield 9; };
expect(collect(a), '7,9,');
let thrown = 0;
Object.defineProperty(a = [1,2,3], 1, {get() { ++thrown; throw Error('getter'); }});
try { collect(a); } catch (e) { expect(e.message, 'getter'); }
expect(thrown, 1);
console.log('iterator verified', gets, closed, thrown);
function sum(list) {
  let result = 0;
  for (const element of list) result += element;
  return result;
}
const dense = [1,2,3,4,5,6,7];
let total = 0;
for (let i = 0; i < 1000; ++i) total += sum(dense);
expect(total, 28000);
expect(sum([2.5,3.5]), 6);
const ordinary = Array.prototype[Symbol.iterator];
try {
  Array.prototype[Symbol.iterator] = function* () { yield 10; yield 20; };
  expect(sum(dense), 30);
} finally { Array.prototype[Symbol.iterator] = ordinary; }
expect(sum(dense), 28);
