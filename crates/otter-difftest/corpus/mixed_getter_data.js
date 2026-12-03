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
fail = true;
try { read(inherited); } catch (error) { console.log(error.message); }
Object.defineProperty(inherited, "value", {value: 11, configurable: true});
sum += read(inherited);
delete inherited.value;
Object.defineProperty(proto, "value", {get() { calls++; return 7; }});
console.log(sum, read(inherited), read(own), calls);
