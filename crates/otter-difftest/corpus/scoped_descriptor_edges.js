const target = {};
const payload = { id: 27 };
let seen;
const proxy = new Proxy(target, {
    defineProperty(obj, key, desc) {
        const noise = Object.entries({ key, desc, payload });
        if (noise[1][1] !== desc || noise[2][1] !== payload) throw Error("pair identity");
        seen = desc;
        return Reflect.defineProperty(obj, key, desc);
    }
});
Object.defineProperty(proxy, "data", { value: payload, configurable: true });
if (seen.value !== payload || Object.hasOwn(seen, "get") || Object.hasOwn(seen, "writable"))
    throw Error("partial data");
const read = () => payload;
Object.defineProperty(proxy, "item", { get: read, set: undefined, enumerable: true });
if (seen.get !== read || !Object.hasOwn(seen, "set") || Object.hasOwn(seen, "value") ||
    target.item !== target.data) throw Error("partial accessor");
console.log(target.item.id);
