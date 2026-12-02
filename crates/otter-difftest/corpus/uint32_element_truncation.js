// Both signed truncation and an independently observable unsigned result.
function mix(words, n) {
    let result = 0;
    for (let i = 0; i < n; i++) result = (result >>> 5) ^ words[i & 3];
    return result;
}
function observe(words, i) {
    const value = words[i];
    return [value ^ 3, value];
}
const words = new Uint32Array([0, 0x7fffffff, 0x80000000, 0xffffffff]);
let sum = 0;
for (let i = 0; i < 100; i++) {
    sum += mix(words, 63 + (i & 7)) + observe(words, i & 3)[1];
}
console.log(sum, observe(words, 3).join(","), observe(words, 4).join(","));
