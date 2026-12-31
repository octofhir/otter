// Only an untouched array-like in the list position can be forwarded.
let effects = [];
const receiver = { offset: 10 };
function sum(a, b, c) {
    "use strict";
    return this.offset + arguments.length + 100 * (a || 0) + 10 * (b || 0) + (c || 0);
}
let apply = Reflect.apply;
function strictAlias(a, b) {
    "use strict";
    const list = arguments;
    a = b;
    return apply(sum, receiver, list) + 1;
}
function strictDirect(a, b) {
    "use strict";
    return Reflect.apply(sum, receiver, arguments);
}
function restDirect(ignored, ...xs) {
    return Reflect.apply(sum, receiver, xs);
}
function restMethod(ignored, ...xs) {
    return sum.apply(receiver, xs);
}
function mutated(a, b) {
    "use strict";
    const xs = arguments;
    xs.length = 3;
    xs[Symbol.iterator] = function() { throw new Error("unexpected iteration"); };
    Object.defineProperty(xs, "2", {get() { effects.push("get"); return 7; }});
    return Reflect.apply(sum, receiver, arguments);
}
function both(a, b) {
    "use strict";
    return Reflect.apply(function(x) { return this[0] === x; }, arguments, arguments);
}
let total = 0;
for (let i = 0; i < 1200; i++) {
    total += strictDirect(1, 2) + strictAlias(1, 2) + restDirect(0, 1, 2) + restMethod(0, 1, 2);
}
const result = [total, strictDirect(), strictAlias(1,2,3,4), restMethod(), restDirect(0,7), both(1,2), mutated(1,2)];
apply = function(target, self, xs) {
    effects.push("alias");
    return xs.length * 10 + xs[0];
};
result.push(strictAlias(3, 5));
Object.defineProperty(Reflect, "apply", {
    get() {
        effects.push("method");
        return function(target, self, list) {
            effects.push(this === Reflect, self === receiver, target === sum);
            return [Array.isArray(list), list.length, list[0]];
        };
    }
});
result.push(strictDirect(6, 8), restDirect(4, 9));
sum.apply = function(self, list) {
    effects.push(this === sum, self === receiver);
    return list[1];
};
result.push(restMethod(3, 2, 1));
JSON.stringify([result, effects]);
