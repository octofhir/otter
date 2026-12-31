// A length-only consumer can be inlined. Mutating, storing and returning the
// same identity must still use the actual arguments object.
function count(xs) { return xs.length; }
function measure(a, b) { "use strict"; return count(arguments); }
function plus(xs, value) { return (value + 1) + xs.length; }
function add(a, b) { "use strict"; return plus(arguments, a); }
function escape(a, b) {
    "use strict";
    const alias = arguments;
    if (a) return alias;
    alias.length = 13;
    return count(arguments);
}
let total = 0;
for (let i = 0; i < 2400; i++) {
    total += measure(1, 2) + add(3, 4) + escape(false, 4);
}
const arities = [measure(), measure(3), measure(null, null), measure(1, 2, 3, 4, 5)];
let hits = 0;
const marker = { id: 23, valueOf() { ++hits; throw this; } };
let caught = false;
try { add(marker, marker, 2); } catch (e) { caught = e === marker; }
const escaped = escape(marker, marker);
let gets = 0;
Object.defineProperty(escaped, "length", { get() { ++gets; return 17; } });
const observed = count(escaped);
count = function(xs) {
    let restricted = false;
    try { xs.callee; } catch (e) { restricted = e instanceof TypeError; }
    return [xs[0] === xs[1], xs[1].id, xs.length, restricted, [...xs][2]];
};
JSON.stringify([total, arities, caught, hits, observed, gets, measure(marker, marker, 7)]);
