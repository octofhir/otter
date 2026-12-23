// A user-defined newTarget can allocate and reenter before installation.
const target = { marker: 19 };
const observer = function () {};
let reads = 0;
function derived(C, arg) {
    const proto = Object.create(C.prototype);
    const ctor = new Proxy(function () {}, {
        get(fn, key) {
            if (key !== "prototype") return fn[key];
            ++reads;
            proto.extra = { value: reads };
            return proto;
        }
    });
    const instance = Reflect.construct(C, [arg], ctor);
    if (Object.getPrototypeOf(instance) !== proto) throw Error("wrong prototype");
    return instance;
}
const ref = derived(WeakRef, target);
const registry = derived(FinalizationRegistry, observer);
registry.register(target, 7, observer);
console.log(ref.deref() === target, registry.unregister(observer), reads);
