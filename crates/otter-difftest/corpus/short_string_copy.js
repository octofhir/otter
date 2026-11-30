// Exercise the native short copy windows at each length and at unaligned
// substring offsets, with both source widths and embedded NULs.
function append(a, b) {
  return a + b;
}
function appendUnit(a, code) {
  return a + String.fromCharCode(code & 255);
}
function slice(a, from, to) {
  return a.slice(from, to);
}
function substring(a, from, to) {
  return a.substring(from, to);
}

const latin = "0123\x00456789abcédefABCDEñxyz";
const wide = "λ界\ud800\udfff123456789abcdef";
const parent = latin.repeat(8);
const view = parent.slice(5, -8);
const latinParts = Array.from({length:25}, (_, n) => latin.slice(0, n));
const wideParts = Array.from({length:13}, (_, n) => wide.slice(0, n));
let checksum = 0;
for (let pass = 0; pass < 300; ++pass) {
  const length = pass % 25;
  const offset = pass % 4;
  const other = ((pass * 7) % 11) + 1;
  const l = latinParts[length];
  const r = wideParts[other];
  const code = (pass * 31) & 255;
  const unit = String.fromCharCode(code);
  const samples = [
    [append(l, latinParts[other]), l.concat(latinParts[other])],
    [append(l, r), l.concat(r)],
    [append(r, l), r.concat(l)],
    [append(r, wideParts[1]), r.concat(wideParts[1])],
    [appendUnit(l, code), l.concat(unit)],
    [appendUnit(r, code), r.concat(unit)],
    [slice(latin, offset, offset + length), latin.slice(offset, offset + length)],
    [substring(latin, offset + length, offset), latin.substring(offset, offset + length)],
    [slice(view, offset, offset + length), parent.slice(5 + offset, 5 + offset + length)],
    [substring(view, offset + length, offset), parent.slice(5 + offset, 5 + offset + length)],
    [slice(view, -3), parent.slice(-11, -8)],
  ];
  for (const [actual, expected] of samples) {
    if (actual !== expected) throw Error(pass + ": " + actual + " ≠ " + expected);
    checksum += actual.length + (actual.charCodeAt(0) || 0);
  }
}
console.log(checksum);
