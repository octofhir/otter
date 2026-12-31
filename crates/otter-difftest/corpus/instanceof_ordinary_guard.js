// Reuse the same bytecode site while changing every direct-hit assumption.
function matches(value, constructor) {
    return value instanceof constructor;
}
function C() {}
const first = new C();
const results = [matches(first, C)];
C.prototype = {};
results.push(matches(first, C));
const second = new C();
results.push(matches(second, C));
Object.defineProperty(C, Symbol.hasInstance, {
    configurable: true,
    get() {
        return function (value) { return value === first; };
    }
});
results.push(matches(second, C), matches(first, C));
delete C[Symbol.hasInstance];
results.push(matches(second, C));
const parent = { [Symbol.hasInstance]() { return false; } };
Object.setPrototypeOf(C, parent);
results.push(matches(second, C));
Object.setPrototypeOf(C, Function.prototype);
let traps = 0;
const proxy = new Proxy({}, {
    getPrototypeOf() { traps++; return C.prototype; }
});
results.push(matches(proxy, C), matches(Object.create(second), C));
C.prototype = 0;
let threw = false;
try { matches(second, C); } catch (e) { threw = e instanceof TypeError; }
const bits = results.map(Number).join("");
if (bits !== "101011011" || traps !== 1 || !threw) throw Error(bits);
console.log(bits, traps, threw);
