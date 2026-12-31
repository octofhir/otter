// Keep the original tagged word across a field join. An alias can replace
// the slot after the assignment and before the next proof.
"use strict";
function copy(src, dst, alias, left, right, choose, replace) {
    if (choose) src.x = left;
    else src.x = right;
    if (replace) alias.x = replace;
    const saved = src.x;
    dst.y = saved;
    return typeof saved;
}
const src = {x: 0}, dst = {y: 0}, alias = {x: 0};
function verify(value, kind) {
    if (typeof value !== kind || !Object.is(value, dst.y))
        throw new Error("lost a forwarded value");
}
for (let i = 0; i < 1800; i++) {
    const flag = (i & 1) === 0;
    verify(flag ? NaN : -0, copy(src, dst, alias, NaN, -0, flag, false));
}
let sum = 0;
for (let i = 0; i < 8; i++) {
    const kind = copy(src, dst, src, NaN, -0, true, {id: i});
    src.x = false;
    const scratch = [i, {id: -1}];
    if (kind !== "object" || dst.y.id !== scratch[0]) throw new Error("lost an edge");
    sum += dst.y.id;
}
for (const value of [null, undefined, "ok", true, 0, -0, NaN]) {
    verify(value, copy(src, dst, alias, value, null, true, false));
}
if (sum !== 28) throw new Error("unexpected sum");
sum;
