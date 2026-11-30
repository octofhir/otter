function codeUnits(data) {
  let text = '';
  for (let i = 0, length = data.length; i < length; ++i) {
    text += String.fromCharCode(data[i]);
  }
  return text;
}

function captured(data) {
  let text = '';
  let i = 0;
  const length = data.length;
  for (; i < length; ++i) text += String.fromCharCode(data[i]);
  function result() {
    return [text, i];
  }
  return result();
}

const values = [];
for (let i = 0; i < 143; ++i) values.push(32 + (i % 91));
let checksum = 0;
for (let i = 0; i < 620; ++i) {
  const text = codeUnits(values);
  const [second, count] = captured(values);
  if (text !== second || count !== values.length) throw Error('advance');
  checksum += text.charCodeAt((i * 7) % values.length);
}

values[23] = 0xd800;
values[41] = -1;
values[79] = 0x10012;
values[113] = 0x2603;
const wide = codeUnits(values);
const expected = values.map(x => String.fromCharCode(x)).join('');
if (wide !== expected || captured(values)[0] !== expected) throw Error('UTF-16 span');

let calls = 0;
const key = 59;
Object.defineProperty(values, key, {
  configurable: true,
  get() { calls++; return 74; },
});
const withGetter = codeUnits(values);
if (calls !== 1 || withGetter.charCodeAt(key) !== 74) throw Error('indexed getter');

const original = String.fromCharCode;
String.fromCharCode = ch => {
  calls++;
  return original(ch + 1);
};
const overridden = codeUnits(values);
String.fromCharCode = original;
if (calls !== values.length + 2 || overridden.charCodeAt(key) !== 75) {
  throw Error('replacement callable');
}
console.log(checksum, wide.length, wide.charCodeAt(23), wide.charCodeAt(41), calls);
