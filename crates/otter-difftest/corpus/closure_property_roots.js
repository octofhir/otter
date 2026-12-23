// Functions sharing bytecode must keep separate own properties and prototypes.
function factory(id) {
    return function Item() { this.id = id; };
}
const grand = factory(1);
const parent = factory(2);
const child = factory(3);
const other = factory(4);
const token = Symbol("item");
const marker = { n: 17 };
child.own = marker;
Object.setPrototypeOf(child, parent);
Object.setPrototypeOf(parent, grand);
grand.shared = marker;
Object.defineProperty(parent, token, { get() { return this.own; } });
if (child.shared !== marker || child[token] !== marker || other.shared !== undefined)
    throw Error("wrong bag");
const proto = { child };
Object.defineProperty(child, "prototype", { value: proto, writable: false });
const instance = new child();
if (instance.id !== 3 || instance.child !== child || !(instance instanceof child))
    throw Error("wrong constructor");
const record = Object.create(child, {
    get value() { return { value: { marker }, enumerable: true }; }
});
if (Object.getPrototypeOf(record) !== child || record.value.marker !== marker)
    throw Error("wrong prototype or descriptor");
Object.setPrototypeOf(child, other);
other.shared = { n: 23 };
if (child.shared !== other.shared || child.own !== marker || child[token] !== undefined)
    throw Error("stale lookup");
console.log(child.shared.n, grand.shared.n, instance.id);
