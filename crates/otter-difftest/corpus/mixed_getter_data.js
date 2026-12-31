// One named site sees both direct data and a getter. The getter may mutate,
// allocate, throw or replace its own descriptor while the call is running.
let calls = 0;
let fail = false;
const proto = {get value() {
  calls++;
  if (fail) throw new Error("getter " + calls);
  return this.offset + 1;
}};
const inherited = Object.assign(Object.create(proto), {offset: 4});
const own = {value: 3};
function read(box) { return box.value; }
let sum = 0;
for (let i = 0; i < 900; i++) sum += read(i % 3 ? inherited : own);
if (calls !== 600 || sum !== 3900) throw new Error("mixed load replay");
fail = true;
try {
  read(inherited);
  throw new Error("missing accessor exception");
} catch (error) {
  if (error.message !== "getter 601") throw error;
  console.log(error.message);
}
Object.defineProperty(inherited, "value", {value: 11, configurable: true});
sum += read(inherited);
if (calls !== 601 || sum !== 3911) throw new Error("own shadow ignored");
delete inherited.value;
Object.defineProperty(proto, "value", {get() { calls++; return 7; }});
const replaced = read(inherited);
const direct = read(own);
if (replaced !== 7 || direct !== 3 || calls !== 602) throw new Error("stale load");
console.log(sum, replaced, direct, calls);
