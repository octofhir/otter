// The callback must run before the next read, even if it mutates the input.
const data = [{ id: 0 }, { id: 1 }];
const groups = Map.groupBy(data, (item, i) => {
    if (!i) data.push({ id: 2 });
    return item.id % 2;
});
if (groups.get(0).length !== 2 || groups.get(0)[1] !== data[2])
    throw new Error("eager groupBy");

const calls = [];
const reason = { original: true };
const source = {
    [Symbol.iterator]() {
        return {
            next() {
                calls.push("next");
                return { value: {}, done: calls.length > 3 };
            },
            return() {
                calls.push("close");
                throw new Error("cleanup");
            }
        };
    }
};
try {
    Map.groupBy(source, () => { calls.push("callback"); throw reason; });
    throw new Error("lost throw");
} catch (e) {
    if (e !== reason) throw e;
}
if (calls.join() !== "next,callback,close") throw new Error(calls.join());
console.log(groups.get(0).length, calls.join());

// An entry getter can grow a built-in array while the Map is consuming it.
const entries = [{
    get 0() { entries.push(["second", 2]); return "first"; },
    1: 1
}];
const dynamic = new Map(entries);
if (dynamic.size !== 2 || dynamic.get("second") !== 2)
    throw new Error("snapshot of array with pair getter");
const keys = [{}, {}, {}, {}, {}, {}];
const pairs = keys.map((key, index) => [key, index]);
const strong = new Map(pairs);
const weak = new WeakMap(pairs);
const set = new Set(keys);
const weakSet = new WeakSet(keys);
for (let i = 0; i < keys.length; ++i) {
    const key = keys[i];
    if (strong.get(key) !== i || weak.get(key) !== i || !set.has(key) || !weakSet.has(key))
        throw new Error("lost dense entry");
}
console.log(dynamic.size, strong.size, set.size);
