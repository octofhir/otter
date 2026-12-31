// Mixed primitive named reads, prototype invalidation and exact getter this.
function probe(value) { return value.numberProbe; }
function charProbe(value) { return value.charAt; }
let missing = 0;
for (let i = 0; i < 6000; ++i) {
  if (probe(i) === undefined) ++missing;
  if (charProbe(i) === undefined) ++missing;
  if (typeof charProbe("x") === "function") ++missing;
}
Object.defineProperty(Number.prototype, "numberProbe", {
  value: 17, writable: true, configurable: true
});
let present = 0;
for (let i = 0; i < 6000; ++i) present += probe(i);
Number.prototype.numberProbe = 23;
console.log("number fields", missing, present, probe(0.5), probe(NaN), probe(Infinity));
delete Number.prototype.numberProbe;
Object.prototype.numberProbe = 31;
let inherited = 0;
for (let i = 0; i < 6000; ++i) inherited += probe(i);
delete Object.prototype.numberProbe;
let getters = 0;
Object.defineProperty(Number.prototype, "numberProbe", {
  configurable: true,
  get: function () {
    "use strict";
    ++getters;
    if (typeof this !== "number") throw Error("boxed getter receiver");
    return this + 2;
  }
});
console.log("number chain", inherited, probe(7), getters);
delete Number.prototype.numberProbe;
console.log("number restored", probe(-0), charProbe(false), charProbe({charAt: 91}));
for (let i = 0; i < 6000; ++i) probe(i);
Object.defineProperty(Object.prototype, "numberProbe", {
  configurable: true,
  get: function () {
    "use strict";
    if (typeof this !== "number") throw Error("inherited boxed receiver");
    return this + 40;
  }
});
console.log("inherited number getter", probe(2.5));
delete Object.prototype.numberProbe;
for (let i = 0; i < 6000; ++i) probe(i);
const originalNumberParent = Object.getPrototypeOf(Number.prototype);
Object.setPrototypeOf(Number.prototype, {numberProbe: 59});
console.log("number prototype override", probe(3));
Object.setPrototypeOf(Number.prototype, originalNumberParent);
const wrapped = new Number(7);
wrapped.numberProbe = 71;
console.log("number wrapper", probe(wrapped), probe(7));
