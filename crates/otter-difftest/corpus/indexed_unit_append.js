function collectToken(source, initial) {
  let token = initial;
  let consumed = 0;
  for (let index = 0; index < source.length; index++) {
    const unit = source[index];
    if (unit === "!") {
      consumed += token.length;
      token = "";
    } else {
      token += unit;
    }
  }
  return token + ":" + consumed;
}

function readUnit(source, index) { return source[index]; }
function sliceUnit(source, index) { return source.slice(index, index + 1); }
function fromCode(code) { return String.fromCharCode(code); }

const initial = "an existing, potentially shared token: ";
const units = "x\u00ff\0y".repeat(39);
const source = initial + "!" + units;
const expected = units + ":" + (2 * initial.length);
let warm = 0;
for (let i = 0; i < 1600; i++) {
  const at = i & 3;
  if (readUnit(units, at) !== sliceUnit(units, at) ||
      fromCode(0x10000 + units.charCodeAt(at)) !== units[at]) {
    throw Error("inconsistent unit cache");
  }
  if (i < 80) {
    const result = collectToken(source, initial);
    if (result !== expected) throw Error("indexed append");
    warm += result.length;
  }
}

const wrapped = "left pad " + source.repeat(3) + " right pad";
const sliced = wrapped.slice(9, 9 + source.length);
const wide = "!\u03bb\ud800";
if (collectToken(sliced, initial) !== expected ||
    collectToken(wide, initial) !== "\u03bb\ud800:" + initial.length ||
    collectToken("!", initial) !== ":" + initial.length ||
    readUnit(units, units.length) !== undefined ||
    sliceUnit(units, units.length) !== "" ||
    fromCode(0x103bb) !== "\u03bb" ||
    fromCode(-1) !== "\uffff" ||
    initial !== "an existing, potentially shared token: ") {
  throw Error("unit string fallback or alias");
}
if (typeof gc === "function") gc();
if (collectToken(source, initial) !== expected ||
    readUnit(units, 1) !== "\u00ff" || sliceUnit(units, 2) !== "\0") {
  throw Error("unit table after collection");
}
console.log("indexed-unit-append:" + warm);
