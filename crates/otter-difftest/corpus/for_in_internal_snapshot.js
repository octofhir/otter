function read(value) {
  let text = "";
  for (const key in value) {
    if (key === "a") delete value.b;
    if (key === "skip") continue;
    text += key;
    if (key === "c") break;
  }
  return text;
}

const original = Array.prototype[Symbol.iterator];
let calls = 0;
Array.prototype[Symbol.iterator] = function () {
  calls++;
  return { next() { return { done: true }; } };
};
try {
  for (let i = 0; i < 120; i++) {
    if (read({ a: 1, b: 2, skip: 3, c: 4, d: 5 }) !== "ac") throw Error("own keys");
    if (read(Object.create({ c: 1 })) !== "c") throw Error("inherited key");
    if (read(null) !== "") throw Error("nullish input");
  }
  if (calls !== 0) throw Error("for-in used the array iterator");
  for (const value of [1]) throw Error("for-of ignored the array iterator");
  if (calls !== 1) throw Error("for-of iterator call count");
} finally {
  Array.prototype[Symbol.iterator] = original;
}
console.log("for-in private snapshot", calls);
