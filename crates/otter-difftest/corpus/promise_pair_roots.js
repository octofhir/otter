// Reentrant thenable adoption and finally must preserve settlement identity.
async function* records(box) {
    yield await Promise.resolve(box);
    yield box;
}

async function run() {
    const box = { id: 21 };
    const other = { id: -1 };
    let finalizers = 0;
    const adopted = new Promise((resolve, reject) => {
        resolve({
            then(accept, decline) {
                accept(box);
                decline(other);
                throw other;
            }
        });
        reject(other);
    });
    const done = () => {
        finalizers++;
        return Promise.resolve({ ignore: true });
    };
    if (await adopted.finally(done) !== box) throw Error("wrong fulfillment");
    const pair = Promise.withResolvers();
    pair.reject(box);
    pair.resolve(other);
    const reason = await pair.promise.finally(done).catch(error => error);
    if (reason !== box || finalizers !== 2) throw Error("wrong rejection");
    const iterator = records(box);
    const first = iterator.next();
    const second = iterator.next();
    const end = iterator.return(other);
    const a = await first;
    const b = await second;
    const c = await end;
    if (a.value !== box || b.value !== box || !c.done || c.value !== other) {
        throw Error("lost generator request");
    }
    console.log(a.value.id + b.value.id, finalizers);
}
run();
