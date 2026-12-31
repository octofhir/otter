// A constructor's numeric projection may fail before a non-number reaches
// the field. The argument expression, store and subsequent ToPrimitive
// calls must remain distinct even if collection moves their operands.
"use strict";
function Cell(x) { this.x = x; }
new Cell(0.5);
let evaluations = 0;
function read(x) {
    const cell = new Cell((evaluations++, x));
    if (x > 2) cell.x = x + 1.5;
    return cell.x;
}
let sum = 0;
for (let i = 0; i < 1024; ++i) sum += read((i & 7) * 0.5);
const negative = Object.is(read(-0), -0);
const nan = Number.isNaN(read(NaN));
const trace = [];
const object = {
    valueOf() {
        trace.push({value: this});
        return 1;
    }
};
const kept = read(object);
let stores = 0;
Object.defineProperty(Cell.prototype, "x", {
    configurable: true,
    set(value) {
        ++stores;
        Object.defineProperty(this, "x", {value, writable: true});
    }
});
const last = read(object);
const result = [sum, negative, nan, kept === object, last === object,
    evaluations, stores, trace.length, trace.every(entry => entry.value === object)];
if (JSON.stringify(result) !== "[2368,true,true,true,true,1028,1,2,true]") {
    throw new Error(JSON.stringify(result));
}
JSON.stringify(result);
