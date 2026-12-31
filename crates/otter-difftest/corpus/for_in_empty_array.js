// The empty snapshot cannot bypass live own, inherited or Proxy keys.
function keysOf(value) {
  const keys = [];
  for (const key in value) keys.push(key);
  return keys.join();
}
const empty = [];
for (let i = 0; i < 200; i++) {
  if (keysOf(empty) !== "") throw Error("initial empty array");
}
Array.prototype[3] = 1;
Array.prototype[Symbol("ignored")] = 1;
if (keysOf(empty) !== "3") throw Error("inherited index");
delete Array.prototype[3];
empty.named = 1;
if (keysOf(empty) !== "named") throw Error("own expando");
delete empty.named;
Object.setPrototypeOf(empty, { inherited: 1 });
if (keysOf(empty) !== "inherited") throw Error("prototype override");
let calls = 0;
Object.setPrototypeOf(empty, new Proxy({ intercepted: 1 }, {
  ownKeys(target) { calls++; return Reflect.ownKeys(target); },
}));
if (keysOf(empty) !== "intercepted" || calls === 0) throw Error("observable prototype");
console.log("for-in-empty-array", calls);
