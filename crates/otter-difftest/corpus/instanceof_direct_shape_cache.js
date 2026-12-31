// A cached direct instance follows both the live constructor proof and
// the receiver's current map. Other prototype depths use the usual walk.
function matches(value, constructor) {
    return value instanceof constructor ? 1 : 0;
}

function Pair() {
    this.car = 1;
    this.cdr = null;
}

function Other() {
    this.car = 2;
}

const prototype = Pair.prototype;
const direct = new Pair();
const child = Object.create(direct);
const alternative = new Other();
let sum = 0;
for (let i = 0; i < 10000; ++i) {
    sum += matches(i & 1 ? direct : null, Pair);
    if ((i & 31) === 0) {
        sum += matches(child, Pair);
        sum += matches(alternative, Pair);
    }
}
console.log(sum, matches(alternative, Other), matches(direct, Other));

if (typeof gc === "function") {
    gc();
    gc();
}
console.log(matches(direct, Pair), matches(child, Pair), matches("pair", Pair));

Object.setPrototypeOf(direct, null);
console.log(matches(direct, Pair), matches(child, Pair));
Object.setPrototypeOf(direct, prototype);
console.log(matches(direct, Pair), matches(child, Pair));

Pair.prototype = {};
const fresh = new Pair();
console.log(matches(fresh, Pair), matches(direct, Pair), matches(child, Pair));

let traps = 0;
const proxy = new Proxy({}, {
    getPrototypeOf() {
        ++traps;
        return Pair.prototype;
    },
});
console.log(matches(proxy, Pair), traps);

let overrides = 0;
Object.defineProperty(Pair, Symbol.hasInstance, {
    value(value) {
        ++overrides;
        return value === 27;
    },
});
console.log(matches(fresh, Pair), matches(27, Pair), overrides);
