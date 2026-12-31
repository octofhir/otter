// Boxing must preserve the primitive payload and every pending argument.
const symbol = Symbol("marker");
const token = { label: "live" };
const text = "abc".repeat(4);
const inputs = [true, -0, text, symbol, 9007199254740993n];
for (const value of inputs) {
  const box = Object(value);
  if (!Object.is(box.valueOf(), value)) throw Error("wrong primitive");
  const parts = Array.prototype.concat.call(value, token);
  if (!Object.is(parts[0].valueOf(), value) || parts[1] !== token)
    throw Error("lost argument");
}
let observed;
Object.defineProperty(String.prototype, "save", {
  configurable: true,
  set(value) {
    "use strict";
    observed = [this, value];
  }
});
text.save = token;
delete String.prototype.save;
if (observed[0] !== text || observed[1] !== token) throw Error("setter receiver");
console.log(inputs.length, observed[0], observed[1].label);
