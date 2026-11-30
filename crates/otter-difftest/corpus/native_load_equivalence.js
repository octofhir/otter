// Native reads of one binding or property may share a value until mutation.
let binding = 13;
var nativeLoadObject = {data: 7, other: 99};

function readBoth(object, effect, replace) {
  const before = binding + object.data;
  const same = binding + object.data;
  if (replace) object.data = 23;
  effect();
  return before + same + binding + object.data + object.other;
}

function noop() {}
let checksum = 0;
for (let i = 0; i < 1700; i++) {
  checksum += readBoth(nativeLoadObject, noop, false);
}
if (checksum !== 1700 * 159) throw Error('read common values');
if (readBoth(nativeLoadObject, noop, true) !== 175) throw Error('direct store changes later read');

let observed = 0;
function update() {
  binding = 50;
  Object.defineProperty(nativeLoadObject, 'data', {
    configurable: true,
    get() { observed++; return observed * 11; },
  });
}
if (readBoth(nativeLoadObject, update, false) !== 232 || observed !== 1) {
  throw Error('callback changes captured binding and named lookup');
}
console.log(checksum, observed, binding);
