// A shaped symbol moves to the side table, then string slots grow twice.
function exercise(seed) {
  const key = Symbol("key");
  const token = {seed};
  const object = {first: token, [key]: token};
  Object.defineProperty(object, key, {
    configurable: true,
    get() { return this.first; }
  });
  for (let i = 0; i < 36; ++i) {
    Object.defineProperty(object, "x" + i, {
      value: {token, i}, enumerable: i % 2 === 0, writable: true
    });
  }
  if (object[key] !== token || Object.getOwnPropertySymbols(object)[0] !== key)
    throw new Error("lost symbol or accessor");
  let sum = 0;
  for (let i = 0; i < 36; ++i) {
    const desc = Object.getOwnPropertyDescriptor(object, "x" + i);
    if (desc.value.token !== token || desc.enumerable !== (i % 2 === 0))
      throw new Error("lost value or descriptor flags");
    sum += desc.value.i;
  }
  return sum + object[key].seed;
}

function mapped(arg) {
  const replacement = {value: 42};
  Object.defineProperty(arguments, "0", {value: replacement});
  if (arg !== replacement) throw new Error("parameter not updated");
  Object.defineProperty(arguments, "0", {writable: false});
  arg = {value: -1};
  if (arguments[0] !== replacement) throw new Error("parameter still mapped");
  return arguments[0].value;
}

console.log(exercise(7), mapped({value: 0}));
