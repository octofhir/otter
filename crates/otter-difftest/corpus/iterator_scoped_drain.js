// Accessors, cached next, and all prior outputs must survive reentrant steps.
let reads = 0;
const source = {
    get [Symbol.iterator]() {
        ++reads;
        return function () {
            if (this !== source) throw Error("iterator receiver");
            let index = 0;
            return {
                get next() {
                    ++reads;
                    const self = this;
                    return function () {
                        if (this !== self) throw Error("next receiver");
                        const n = index++;
                        return { done: n === 25, value: { n, payload: [n + 1] } };
                    };
                }
            };
        };
    }
};
function gather(...items) { return items; }
const entries = gather(...source);
if (reads !== 2 || entries.length !== 25) throw Error("protocol");
const kept = entries.values().filter(item => {
    const row = [item, { n: item.n }];
    return row[1].n % 2 === 0;
}).toArray();
const chunks = kept.values().chunks(4).toArray();
const windows = kept.values().windows(3).toArray();
if (chunks.length !== 4 || chunks[3][0] !== entries[24] ||
    windows.length !== 11 || windows[0][1] !== entries[2] ||
    windows[10][2].payload[0] !== 25) throw Error("buffer identity");
console.log(reads, chunks.length, windows.length);
