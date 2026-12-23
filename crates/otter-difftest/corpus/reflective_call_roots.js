// Both operands must survive reentry, including revocation inside [[Delete]].
function check(ok) {
    if (!ok) throw new Error("lost reflective operand");
}

function C() {}
const bound = C.bind(null);
const key = Symbol("private fixture");
let calls = 0;
const matcher = {
    get [Symbol.hasInstance]() {
        const token = { owner: this };
        return function (value) {
            calls++;
            return token.owner === this && value instanceof bound;
        };
    }
};

function probe(i) {
    const item = new C();
    item[key] = i;
    check(item instanceof matcher);
    check({ [Symbol.toPrimitive]() { return [key][0]; } } in item);
    const proxy = new Proxy(item, {
        deleteProperty(target, name) {
            check([target, name][0][name] === i);
            return true;
        }
    });
    check(delete proxy[key]);
    check(item[key] === i);
}
for (let i = 0; i < 32; ++i) probe(i);

const locked = Object.defineProperty({}, key, { value: 17 });
const pair = Proxy.revocable(locked, {
    deleteProperty() {
        pair.revoke();
        return [{ ok: true }][0].ok;
    }
});
let rejected = false;
try {
    delete pair.proxy[key];
} catch (error) {
    rejected = error instanceof TypeError;
}
check(rejected && locked[key] === 17);
console.log(calls, rejected);
