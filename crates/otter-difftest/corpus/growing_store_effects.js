// A named append can allocate backing storage. The array and its contents
// must survive that call, and a setter can replace the second element.
function appendAndRead(record, values, index) {
    // Get an independent optimizing entry under the normal tier policy.
    for (let spin = 0; spin < 4; ++spin) {}
    const first = values[index];
    record.extra = first;
    return first.n + values[index + 1].n;
}
const values = [{n: 1}, {n: 2}, {n: 3}];
let sum = 0;
let last;
for (let i = 0; i < 3000; i++) {
    last = {a: i, b: i, c: i, d: i};
    sum += appendAndRead(last, values, i & 1);
    if (last.extra !== values[i & 1]) throw new Error("lost field");
}
let calls = 0;
const setter = {set extra(value) {
    ++calls;
    values[1] = {n: value.n + 7};
}};
const changed = appendAndRead(setter, values, 0);
if (sum !== 12000 || calls !== 1 || changed !== 9) throw new Error("invalid append effects");
console.log(sum, changed, calls, last.extra.n);
