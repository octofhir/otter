// PrivateFieldAdd initializes an own element after evaluating its initializer.
// Super can return an existing object, an exotic receiver, or a proxy.
(function () {
  class Base {
    constructor(receiver) { return receiver; }
  }
  let count = 0;
  function makeClass() {
    return class extends Base {
      #n = ++count;
      static read(receiver) { return receiver.#n; }
    };
  }
  const Stamp = makeClass();
  const Independent = makeClass();
  const parent = {};
  const child = Object.create(parent);
  const target = {};
  function trap() { throw Error('private operation ran a proxy trap'); }
  const proxy = new Proxy(target, {has: trap, defineProperty: trap, getOwnPropertyDescriptor: trap});
  for (const receiver of [parent, child, proxy, [], function () {}, Object.freeze({}), Object.freeze([])]) {
    const expected = count + 1;
    if (new Stamp(receiver) !== receiver || Stamp.read(receiver) !== expected) {
      throw Error('first stamp');
    }
    let duplicate = false;
    try { new Stamp(receiver); } catch (error) { duplicate = error instanceof TypeError; }
    if (!duplicate || count !== expected + 1) throw Error('duplicate stamp');
    new Independent(receiver);
    if (Stamp.read(receiver) !== expected || Independent.read(receiver) !== count) {
      throw Error('distinct private names');
    }
  }
  if (Object.getOwnPropertySymbols(parent).length || Reflect.ownKeys(target).length) {
    throw Error('private field escaped');
  }
  class Methods extends Base {
    #m() { return 23; }
    static invoke(obj) { return obj.#m(); }
  }
  for (const obj of [parent, child, proxy]) {
    new Methods(obj);
    if (Methods.invoke(obj) !== 23) throw Error('private method brand');
    let duplicate = false;
    try { new Methods(obj); } catch (e) { duplicate = e instanceof TypeError; }
    if (!duplicate) throw Error('duplicate method brand');
  }
  return count;
})()
