// The first record builds the shape; later records must never reuse the object.
function* values(a, b) { yield a; return b; }
const a = { id: 21 }, b = { id: 22 };
const g = values(a, b);
const x = g.next(), y = g.next(), z = g.next();
if (x.value !== a || x.done || y.value !== b || !y.done || !z.done || z.value !== undefined)
    throw Error("generator settlement");
const it = [a, b].values();
const first = it.next(), second = it.next();
const end = it.next(), again = it.next();
first.value = b;
if (first === second || end === again || second.value !== b || x.value !== a ||
    Object.getPrototypeOf(again) !== Object.prototype || Object.keys(end).join() !== "value,done")
    throw Error("record shape or identity");
console.log(x.value.id + y.value.id, end.done);
