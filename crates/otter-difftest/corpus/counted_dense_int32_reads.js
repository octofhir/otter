// Predecremented trip count, two independent induction starts and a
// stable source layout. A boxed, fractional or effectful source still
// performs the original computed read with the current locals.
function mix(source, output, i, j, n) {
    let sum = 0;
    while (--n >= 0) {
        const digit = source[i++];
        sum = (sum + (digit >> 4)) | 0;
        output[j] = (output[j] + (digit & 31)) & 1023;
        ++j;
    }
    return sum;
}

const doubles = [0.5, 1, 18, 35, 52, 69, 86, 103, 120];
const integers = [0, 1, 18, 35, 52, 69, 86, 103, 120];
const output = [0.5, 0, 0, 0, 0, 0, 0, 0, 0];
let warm = 0;
for (let round = 0; round < 3000; ++round) {
    warm += mix(round & 7 ? doubles : integers, output, 2, 1, 6);
}
console.log(warm, output.join(","));

if (typeof gc === "function") {
    gc();
    gc();
}
console.log(mix(doubles, output, 2, 1, 6), output.join(","));
console.log(mix(doubles, output, 2, 1, 0), mix(doubles, output, 2, 1, -2147483648));

const mixed = [0.5, 18.25, -0, NaN, 4294967329, -2147483648, 2147483648];
console.log(mix(mixed, output, 1, 2, 6), output.join(","));

let calls = 0;
const guarded = new Proxy(doubles, {
    get(target, key, receiver) {
        if (key === "6") ++calls;
        return Reflect.get(target, key, receiver);
    },
});
console.log(mix(guarded, output, 4, 5, 5), calls, output.join(","));

let getterCalls = 0;
Object.defineProperty(doubles, "7", {
    get() {
        ++getterCalls;
        return 84;
    },
});
console.log(mix(doubles, output, 6, 2, 2), getterCalls, output.join(","));

const alias = [0.5, 18, 35, 52, 69, 86, 103, 120];
console.log(mix(alias, alias, 1, 2, 6), alias.join(","));
