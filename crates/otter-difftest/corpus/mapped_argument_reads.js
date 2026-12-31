// A scalar read observes each live binding while the original index exists.
function fixed(a, b) { const list = arguments; a = b; return list[0]; }
function dynamic(a, b, k) { const list = arguments; a = 18; b = 29; return list[k]; }
function dup(a, a) { const list = arguments; a = 31; return list[0] + list[1]; }
function capture(a, b) {
    const list = arguments;
    function update() { a = b; }
    update();
    return list[0];
}
let n = 0;
for (let i = 0; i < 900; i++) {
    n += fixed(i, 2) + dynamic(2, 3, i & 1) + dup(1, 2) + capture(1, 4);
}
const values = [n, fixed(), dynamic(1, 2, 3, 87), dynamic(1,2,"1"), dup(4, 8), dup(6)];
let saved, hits = 0;
Object.defineProperty(Object.prototype, "-5", {
    configurable: true,
    get() {
        ++hits;
        saved = this;
        this[0] = {v: 17};
        this.length = 43;
        delete this[1];
        this[1] = 20;
        return 9;
    }
});
function publish(a, b) {
    const list = arguments;
    a = {v: 8};
    const first = list[0].v;
    const miss = list[-5];
    const value = a.v;
    b = 42;
    a = {v: 30};
    return [first, miss, value, list.length, list[0].v, list[1], b];
}
values.push(publish({v:1}, 2), saved[0].v, hits);
delete Object.prototype["-5"];
let converted = 0;
function coerce(a, b) {
    const list = arguments;
    const key = { toString() { ++converted; a = b; return "0"; } };
    return list[key];
}
values.push(coerce(1, 41), converted);
function absent(x) { const a = arguments; x = 50; return a[0]; }
Object.defineProperty(Object.prototype, "0", {
    configurable: true, get() { return 90; }
});
const fromPrototype = absent();
delete Object.prototype["0"];
values.push(fromPrototype);
// Even a syntactically direct read with no writes can expose its receiver.
Object.defineProperty(Object.prototype, "8", {
    configurable: true, get() { this[0] = 23; return 1; }
});
function direct(x) { const y = arguments[8]; return x + y; }
function keyRead(x, k) { const y = arguments[k]; return x + y; }
values.push(direct(2), keyRead(2, 8));
delete Object.prototype["8"];
function outer(offset) {
    return function probe(a, k) {
        const xs = arguments;
        let sum = 0;
        for (let i = 0; i < 4; i++) {
            try {
                const ys = xs;
                if (i === 1) continue;
                a += 1;
                sum += ys[i === 2 ? k : 0];
            } catch (e) {
                sum += offset + xs.length + e;
            } finally {
                sum += 1;
            }
        }
        return sum + a;
    };
}
const probe = outer(10);
Object.defineProperty(Object.prototype, "-7", {
    configurable: true,
    get() { throw 7; }
});
const recovered = probe(3, -7);
delete Object.prototype["-7"];
if (recovered !== 39 || probe(3, 0) !== 25) throw new Error("incorrect arguments control flow");
values.push(recovered);
JSON.stringify(values);
