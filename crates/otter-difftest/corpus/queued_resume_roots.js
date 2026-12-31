// Resume both arms of await after a derived constructor call.
// Keep the same object in a captured binding, a spilled argument and a
// fulfilled or rejected promise while other continuations run.
class Base {
  constructor(first, ...rest) {
    if (new.target !== Derived || rest[rest.length - 1] !== first)
      throw Error("lost super arguments");
    this.item = first;
  }
}
class Derived extends Base {
  constructor(args) {
    super(...args);
  }
}

async function resume(item, reject) {
  const args = [item, 1, 2, 3, 4, 5, 6, 7, 8, item];
  const box = new Derived(args);
  let result;
  try {
    result = await (reject ? Promise.reject(item) : Promise.resolve(item));
    if (reject) throw Error("expected rejection");
  } catch (error) {
    if (!reject || error !== item) throw error;
    result = error;
  }
  if (typeof gc === "function") gc();
  const copy = [args].map(values => new Derived(values))[0];
  if (box.item !== result || copy.item !== result || result !== item)
    throw Error("lost resumed argument");
  return result.id;
}

Promise.all([resume({ id: 17 }, false), resume({ id: 25 }, true)]).then(
  values => console.log(values[0] + values[1]),
  error => console.log("resume failed", String(error))
);
