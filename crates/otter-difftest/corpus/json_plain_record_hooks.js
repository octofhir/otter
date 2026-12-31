// A member plan may skip user code only while receiver and prototype layouts agree.
const make = n => ({ 'a"b': n, '\n': 'x', '\ud800': undefined, z: -0 });
const expect = (a, b) => { if (a !== b) throw Error(a + ' != ' + b); };
const key = '"a\\"b"';
for (let n = 0; n < 80; n++) {
  expect(JSON.stringify(make(n)), '{' + key + ':' + n + ',"\\n":"x","z":0}');
}
let calls = 0;
try {
  Object.defineProperty(Object.prototype, 'toJSON', {
    configurable: true,
    get() {
      calls++;
      return function(k) { return k === '' ? 'root' : 6; };
    },
  });
  expect(JSON.stringify(make(1)), '"root"');
} finally { delete Object.prototype.toJSON; }
expect(calls, 1);
const row = make(3);
Object.defineProperty(row, 'toJSON', {value() { return 'own'; }});
expect(JSON.stringify(row), '"own"');
const nested = make(1);
nested['a"b'] = { toJSON() { nested.z = 'changed'; return 7; } };
expect(JSON.stringify(nested), '{' + key + ':7,"\\n":"x","z":"changed"}');
let hits = 0;
const proxy = new Proxy({}, {get(_, name) {
  if (name === 'toJSON') { hits++; return function() { return 17; }; }
}});
Object.setPrototypeOf(nested, proxy);
expect(JSON.stringify(nested), '17'); expect(hits, 1);
const nil = Object.create(null); nil.a = 1; nil.b = 2;
for (let i = 0; i < 12; i++) expect(JSON.stringify(nil), '{"a":1,"b":2}');
const r = { a: 1, b: 2 };
Object.defineProperty(r, 'b', {enumerable:true, get() { calls++; return this.a + 1; }});
expect(JSON.stringify(r), '{"a":1,"b":2}'); expect(calls, 2);
const ancestor = {outer: null};
ancestor.outer = { toJSON() { delete ancestor.outer; return ancestor; } };
let cycle = false;
try { JSON.stringify(ancestor); } catch (e) { cycle = e instanceof TypeError; }
expect(cycle, true);
expect(JSON.stringify({a:-2147483648, b:2147483647, c:-0, d:NaN}), '{"a":-2147483648,"b":2147483647,"c":0,"d":null}');
expect(JSON.stringify({a:'\udc00'}), '{"a":"\\udc00"}');
console.log('record hooks', calls, hits);
