// Alternating source widths, OSR entries and an inherited setter preserve
// ordinary lookup, own-key order, enumeration and later descriptor changes.
const columns = ["a", "b", "c", "d", "e", "f", "g", "h"];
const seed = {a:1, b:2, c:3, d:4, e:5, f:6, g:7, h:8};
function record(keys, value) {
  const result = {};
  for (let i = 0; i < keys.length; i++) result[keys[i]] = value + i;
  return result;
}
let total = seed.h;
for (let i = 0; i < 400; ++i) {
  const result = record(i % 5 ? columns : ["a"], i);
  total += result.a + (result.h || 0);
}
let observed = 0;
Object.defineProperty(Object.prototype, "c", {
  configurable: true, set(value) { observed += value; }
});
const value = record(columns, 10);
delete Object.prototype.c;
Object.defineProperty(value, "e", {get() { return 41; }});
const key = Symbol("key");
value[key] = 9;
console.log(total, observed, JSON.stringify(value), Object.keys(value).join(","), value[key]);
