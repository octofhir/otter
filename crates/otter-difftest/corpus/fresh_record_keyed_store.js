// Computed stores to an ordinary allocation can still hit indexed setters,
// invoke ToPropertyKey, throw or change the receiver's prototype.
const symbol = Symbol("own");
let converted = 0, stored = 0, rejected = 0;
const key = { [Symbol.toPrimitive]() { converted++; return "name"; } };
const description = { set(value) { stored += value; }, configurable: true };
const proto = Object.defineProperty({0: 17}, "1", description);
const fail = { toString() { throw new Error("key"); } };
function record(first, value) {
    const row = {};
    Object.setPrototypeOf(row, proto);
    row[first] = value;
    row[0] = 5;
    row[1] = 3;
    row[symbol] = value;
    return (row.name || 0) + row[0] + row[symbol];
}
let sum = 0;
for (let i = 0; i < 600; i++) sum += record(i % 3 ? "name" : key, i);
try { record(fail, 30); } catch (error) { rejected += error.message === "key"; }
console.log(sum, converted, stored, rejected, proto[0]);
