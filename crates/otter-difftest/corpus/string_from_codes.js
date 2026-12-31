// Preserve UTF-16 even for unpaired surrogates and supplementary characters.
const point = String.fromCodePoint;
const unit = String.fromCharCode;
function make(x) { return String.fromCodePoint(x); }
function read(x) { return String.fromCodePoint(x).length; }
let sum = 0;
for (let i = 0; i < 2400; i++) {
    sum += make(i & 255).charCodeAt(0) + read(i & 255);
}
if (point() !== "" || unit() !== "" || make(-0) !== "\0") throw 1;
if (point(0xd800).charCodeAt(0) !== 0xd800 || point(0xdfff).charCodeAt(0) !== 0xdfff) throw 2;
if (make(0x10041) !== "\ud800\udc41" || read(0x10041) !== 2) throw 3;
if (point(0x10ffff) !== "\udbff\udfff" || point(0x100) !== "\u0100") throw 4;
if (unit(0x10041, -1.9, 2 ** 64, NaN, Infinity) !== "A\uffff\0\0\0") throw 5;
for (const bad of [-1, 1.1, 0x110000, NaN, Infinity, -Infinity, 2 ** 32 + 65]) {
    let caught = false;
    try { make(bad); } catch (e) { caught = e instanceof RangeError; }
    if (!caught) throw 6;
}
let seen = "";
function arg(label, n) {
    return { valueOf() { seen += label; return n; } };
}
const result = point(65, arg("a", 66), arg("b", 0x10041), arg("c", 67));
if (result !== "AB\ud800\udc41C" || seen !== "abc") throw 7;
if (unit(65, arg("d", 0x10042), arg("e", 67)) !== "ABC" || seen !== "abcde") throw 8;
let caught = false;
try { point(arg("f", 1.5), arg("g", 0)); } catch (e) { caught = e instanceof RangeError; }
if (!caught || seen !== "abcdef") throw 9;
for (const convert of [point, unit]) {
    for (const bad of [Symbol(), 65n]) {
        let failed = false;
        try { convert(bad, arg("h", 65)); } catch (e) { failed = e instanceof TypeError; }
        if (!failed || seen !== "abcdef") throw 10;
    }
}
if (String() !== "" || new String(result).valueOf() !== result || String(Symbol("x")) !== "Symbol(x)") throw 11;
console.log(sum, result.length, seen);
