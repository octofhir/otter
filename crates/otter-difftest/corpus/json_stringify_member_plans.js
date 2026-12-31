// Each call can mutate a member layout while an outer enumeration is live.
const eq = (a, b) => { if (a !== b) throw new Error(JSON.stringify([a, b])); };
for (let i = 0; i < 90; i++) {
  const obj = { a: 1, b: 2 };
  eq(JSON.stringify(obj), '{"a":1,"b":2}');
  obj.a = { toJSON(key) {
    eq(key, 'a');
    Object.defineProperty(obj, 'b', { get() { return 4; } });
    return JSON.stringify({ a: i, b: i });
  } };
  eq(JSON.stringify(obj), '{"a":"{\\"a\\":' + i + ',\\"b\\":' + i + '}","b":4}');
}
const original = { toJSON(k) { eq(k, ''); return 13; } };
eq(JSON.stringify(original, function(k, v) {
  eq(this[''], original); eq(v, 13); return v;
}), '13');
const ancestor = { child: { get cycle() { return ancestor; } } };
let cyclic = false;
try { JSON.stringify(ancestor); } catch (e) { cyclic = e instanceof TypeError; }
eq(cyclic, true);
eq(JSON.stringify([1,,undefined,Symbol(),-0,Infinity]), '[1,null,null,null,0,null]');
eq(JSON.stringify({9:9,1:1,a:0}, ['a','1']), '{"a":0,"1":1}');
console.log('stringify verified');
