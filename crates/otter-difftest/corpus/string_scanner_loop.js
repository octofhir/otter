// The loop's ordinary receiver proves the source field layout before any
// read. A guarded builtin lookup may leave to the original loop entry.
"use strict";
function scan(box) {
    const end = box.end;
    let sum = 0;
    for (let i = 0; i < end; i++) {
        box.position = i;
        if ((i & 1) === 0) sum = (sum * 31 + box.source.charCodeAt(i + (box.position & 0))) | 0;
    }
    return sum;
}
function state(end, source) {
    return { end, position: -1, source };
}
const one = "abcdefghijklmnopqrstuv".repeat(8);
const wide = "αβγδεζηθικλμνξοπρστυφχ".repeat(8);
const first = state(44, one);
const second = state(44, wide.substring(4, 80));
let result = 0;
for (let i = 0; i < 700; i++) {
    result = (result + scan(i & 1 ? first : second)) | 0;
}
console.log(result, first.position, second.position);
const skipped = state(0, null);
console.log(scan(skipped), skipped.position);
const rope = state(44, one + wide);
if (typeof gc === "function") { gc(); gc(); }
console.log(scan(rope), rope.position);

let reads = 0, calls = 0;
const desc = Object.getOwnPropertyDescriptor(String.prototype, "charCodeAt");
Object.defineProperty(String.prototype, "charCodeAt", {
    configurable: true,
    get() {
        ++reads;
        return function (index) {
            ++calls;
            if (first.position !== index) throw Error("store order");
            return index;
        };
    }
});
console.log(scan(skipped), reads, calls);
console.log(scan(first), reads, calls, first.position);
Object.defineProperty(String.prototype, "charCodeAt", desc);
console.log(scan(first), scan(second));

const changed = state(6, null);
changed.source = {
    charCodeAt(index) {
        return changed.position === index ? -3 * (index + 1) : 99;
    }
};
console.log(scan(changed), changed.position);
