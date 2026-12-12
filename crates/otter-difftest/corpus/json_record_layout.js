// Repeated JSON records use the same own layout, including nested moving values.
function check(condition, message) {
  if (!condition) throw Error(message);
}
const records = [];
for (let i = 0; i < 32; i++) {
  const [first, second] = JSON.parse(
    '[{"label":"one","nested":{"name":"first"},"__proto__":{"ok":1}},' +
    '{"label":"two","nested":{"name":"second"},"__proto__":{"ok":2}}]',
  );
  const desc = Object.getOwnPropertyDescriptor(first, "__proto__");
  check(Object.getPrototypeOf(first) === Object.prototype, "record prototype");
  check(desc.value.ok === 1 && desc.writable && desc.enumerable && desc.configurable, "data descriptor");
  check(Object.keys(first).join() === "label,nested,__proto__", "record order");
  check(second.nested.name === "second" && second.__proto__.ok === 2, "record values");
  records.push(first.nested, second.nested);
}
check(records.length === 64 && records[0].name === "first" && records[63].name === "second", "retained children");
const repeated = JSON.parse('{"two":0,"2":2,"o":1,"1":1,"tw\\u006f":3}');
check(Object.keys(repeated).join() === "1,2,two,o" && repeated.two === 3, "index order and duplicate");
const lone = JSON.parse('{"\\ud800":"ok","\\ud801":"again"}');
check(Object.keys(lone)[0].charCodeAt(0) === 0xd800 && lone["\ud801"] === "again", "WTF-16 keys");
const unicode = JSON.parse('{"départ":1,"d\\u00e9part":2}');
check(Object.keys(unicode).join() === "départ" && unicode["départ"] === 2, "borrowed and escaped key");
const numbers = JSON.parse("[-0,2147483647,-2147483648,2147483648,-2147483649,18446744073709551616,1.25,1e+4]");
const expected = [-0, 2147483647, -2147483648, 2147483648, -2147483649, 18446744073709551616, 1.25, 1e4];
check(numbers.every((value, index) => Object.is(value, expected[index])), "integer limits, negative zero and float fallback");
console.log("json-record-layout", records.length, repeated.two);
