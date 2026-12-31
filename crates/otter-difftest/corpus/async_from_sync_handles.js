// The adapter caches next once, but reads return at close time.
async function consume(reject) {
    const marker = { code: 23 };
    let reads = 0;
    let closes = 0;
    const source = {
        [Symbol.iterator]() { return this; },
        get next() {
            reads++;
            return function () {
                if (this !== source) throw Error("wrong receiver");
                return {
                    get done() { return [false][0]; },
                    get value() {
                        return reject ? Promise.reject(marker) : Promise.resolve(marker);
                    }
                };
            };
        },
        get return() {
            const receiver = this;
            return function () {
                if (this !== receiver || this !== source) throw Error("lost iterator");
                closes++;
                return { done: true };
            };
        }
    };
    let seen = false;
    try {
        for await (const item of source) {
            seen = !reject && item === marker;
            break;
        }
    } catch (error) {
        seen = reject && error === marker;
    }
    if (!seen || reads !== 1 || closes !== 1) throw Error("adapter state");
    return marker.code;
}
consume(false).then(a => consume(true).then(b => console.log(a + b)));
