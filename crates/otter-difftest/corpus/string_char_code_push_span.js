function appendAll(target, source) {
  for (let i = 0, length = source.length; i < length; ++i) {
    target.push(source.charCodeAt(i));
  }
}

const latin = "z" + "A".repeat(118) + "\x80\xff!";
const wide = "A".repeat(69) + "\u2603\ud800ZZ";
let total = 0;
for (let round = 0; round < 180; ++round) {
  const target = [null, "prefix"];
  const source = round % 29 === 0 ? wide : latin;
  appendAll(target, source);
  if (target.length !== source.length + 2 || target[0] !== null || target[1] !== "prefix") {
    throw Error("append span extent");
  }
  const sample = round % source.length;
  if (target[sample + 2] !== source.charCodeAt(sample)) throw Error("append span unit");
  if (round === 145 || round === 179) {
    for (let i = 0; i < source.length; ++i) {
      if (target[i + 2] !== source.charCodeAt(i)) throw Error("append span contents");
    }
  }
  total += target.length;
}
let calls = 0;
const custom = [];
custom.push = function(value) { calls++; return Array.prototype.push.call(this, value + 1); };
appendAll(custom, latin);
if (calls !== latin.length || custom[0] !== latin.charCodeAt(0) + 1 ||
    custom.at(-1) !== latin.charCodeAt(latin.length - 1) + 1) {
  throw Error("custom push must be called for every unit");
}
console.log(total, calls, custom.at(-1));
