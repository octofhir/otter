// Reads of builtin metadata and partial updates must not reset earlier fields.
function sample(a, b) { return a + b; }
function check(fn, expected) {
  const name = Object.getOwnPropertyDescriptor(fn, "name");
  if (name.value !== expected || name.enumerable || name.writable || !name.configurable)
    throw new Error("builtin name");
  const token = {label: expected};
  Object.defineProperty(fn, "name", {value: token, enumerable: true});
  Object.defineProperty(fn, "name", {writable: true});
  const after = Object.getOwnPropertyDescriptor(fn, "name");
  if (after.value !== token || !after.enumerable || !after.writable || !after.configurable)
    throw new Error("partial descriptor");
  Object.defineProperty(fn, "length", {get() { return token; }});
  for (let i = 0; i < 12; ++i) Object.defineProperty(fn, "key" + i, {value: token});
  if (fn.length !== token || fn.key11 !== token) throw new Error("lost getter or bag");
  if (!delete fn.name || Object.hasOwn(fn, "name")) throw new Error("deleted name");
  return fn.length.label;
}

console.log(check(sample.bind(null, 1), "bound sample"), check(Math.abs, "abs"));
