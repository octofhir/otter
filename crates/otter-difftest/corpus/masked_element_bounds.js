// The mask may be negative, exceed the length, or be selected on an OSR edge.
function scan(bytes, mask, start, count) {
    let sum = 0;
    for (let i = start; i < start + count; i++) sum += bytes[(i * 3) & mask] || 0;
    return sum;
}
const values = new Uint8Array([3, 5, 7, 11, 13, 17, 19, 23]);
let total = 0;
for (const mask of [7, 7, 7, 7, -1, 15, 3, 0]) {
    total += scan(values, mask, -15, 192);
    total += scan(values, mask, 0, 0);
}
console.log(total);
