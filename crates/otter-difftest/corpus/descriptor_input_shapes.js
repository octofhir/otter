// Cache a data layout, then change the receiver, prototype and read behavior.
(() => {
  const target = {};
  function define(value) {
    Object.defineProperty(target, 'v', { value, writable: true, configurable: true });
  }
  for (let i = 0; i < 80; i++) define(i);
  const before = Object.getOwnPropertyDescriptor(target, 'v');
  const inherited = Object.create(null);
  inherited.configurable = true;
  inherited.get = function () { return true; };
  Object.defineProperty(Object.prototype, 'enumerable', inherited);
  try {
    define(81);
  } finally {
    delete Object.prototype.enumerable;
  }
  const changed = Object.getOwnPropertyDescriptor(target, 'v');
  const reads = [];
  const descriptor = {
    get enumerable() {
      reads.push('enumerable');
      this.value = 22;
      return false;
    },
    value: 9,
    configurable: true,
  };
  Object.defineProperty(target, 'v', descriptor);
  const proxied = new Proxy({ value: 7 }, {
    has(o, k) { reads.push('has-' + k); return Reflect.has(o, k); },
    get(o, k) { reads.push('get-' + k); return Reflect.get(o, k); },
  });
  Reflect.defineProperty({}, 'v', proxied);
  let mixed = false;
  try { Object.defineProperty({}, 'v', { value: 1, get: undefined }); }
  catch (err) { mixed = err instanceof TypeError; }
  console.log(before.value, before.enumerable, changed.value, changed.enumerable,
              target.v, mixed, reads.join(','));
})();
