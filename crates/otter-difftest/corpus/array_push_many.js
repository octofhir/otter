function emit(array, left, right) {
  return array.push('emit', left, right, '\n');
}
function eight(array, a, b, c, d, e, f, g, h) {
  return array.push(a, b, c, d, e, f, g, h);
}
const retained = [];
for (let i = 0; i < 1800; ++i) {
  const item = {i, label: 'v' + i};
  const n = emit(retained, item, i + 0.25);
  if (n !== (i + 1) * 4) throw Error('push length');
  const dense = [1, 2];
  if (eight(dense, i, i + 1, i + 2, i + 3, i + 4, i + 5, i + 6, i + 7) !== 10 ||
      dense[2] !== i || dense[9] !== i + 7) throw Error('growing numeric push');
}
for (let i = 0; i < 1800; ++i) {
  if (retained[4 * i] !== 'emit' || retained[4 * i + 1].i !== i ||
      retained[4 * i + 1].label !== 'v' + i || retained[4 * i + 2] !== i + 0.25 ||
      retained[4 * i + 3] !== '\n') throw Error('published roots and order');
}
const frozen = Object.freeze(['entry']);
let caught = false;
try { emit(frozen, 1, 2); } catch (error) { caught = error instanceof TypeError; }
if (!caught) throw Error('frozen Array');
let calls = 0;
const own = [];
Object.defineProperty(own, 'push', {get() {
  calls++;
  return function (tag, left, right, lf) {
    if (this !== own || tag !== 'emit' || lf !== '\n') throw Error('receiver or arguments');
    return left + right;
  };
}});
if (emit(own, 3, 4) !== 7 || calls !== 1 || own.length !== 0) throw Error('method override');
console.log(retained.length, retained[retained.length - 3].label, calls);
