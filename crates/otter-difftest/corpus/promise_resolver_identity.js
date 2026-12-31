// Functions in a pair share settlement state, but no observable properties.
async function test() {
    const a = Promise.withResolvers();
    const b = Promise.withResolvers();
    const first = { id: 21 };
    const second = { id: 23 };
    const settle = a.resolve;
    Object.defineProperty(settle, "name", { value: "accept" });
    settle.extra = first;
    Object.freeze(settle);
    a.reject.extra = second;
    if (a.reject.name !== "" || a.reject.length !== 1 || a.reject.extra !== second ||
        settle.extra !== first || b.resolve.extra !== undefined || b.resolve.name !== "") {
        throw Error("resolver metadata leaked");
    }
    const result = b.promise.catch(reason => reason);
    settle({ then(resolve) { resolve(first); } });
    b.reject(second);
    a.reject(second);
    b.resolve(first);
    if (await a.promise !== first || await result !== second) throw Error("wrong settlement");
    console.log(settle.name, a.reject.extra.id, first.id);
}
test();
