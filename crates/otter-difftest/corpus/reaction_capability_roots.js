// A derived promise retains its own resolve and reject functions while the
// reaction handler runs. Exercise both outcomes and an extra thenable job.
class Reaction extends Promise {}
const source = { id: 41 };
const reason = { id: 7 };
const original = Reaction.resolve(source);
const fulfilled = original.then(value => {
    const pair = new Map([[value, { result: value.id + 1 }]]);
    return { then(resolve) { resolve(pair.get(source)); } };
});
const rejected = original.then(value => {
    const errors = new Set([value, reason]);
    if (errors.has(source)) throw reason;
    throw new Error("lost rejection input");
});
if (!(fulfilled instanceof Reaction && rejected instanceof Reaction)) {
    throw new Error("lost promise species");
}
rejected.then(
    () => { throw new Error("unexpected fulfillment"); },
    error => {
        if (error !== reason) throw new Error("lost rejection identity");
        console.log("rejected", error.id);
    }
);
fulfilled.then(value => {
    if (value.result !== 42) throw new Error("lost fulfillment value");
    console.log("fulfilled", value.result);
});
