// The callable loaded before argument evaluation stays live if evaluation
// replaces the method and moves the heap. Both closures share a function ID.
(function () {
  function make(delta) {
    return function (x) { return this.base + delta + x; };
  }
  const proto = {compute: make(3)};
  const receiver = Object.create(proto);
  receiver.base = 11;
  const replacement = make(17);
  let change = false;
  function argument() {
    if (change) {
      change = false;
      proto.compute = replacement;
      if (typeof gc === "function") gc();
    }
    return 1;
  }
  function invoke(obj) {
    return obj.compute(argument());
  }
  for (let i = 0; i < 1600; i++) {
    if (invoke(receiver) !== 15) throw Error("warm method");
  }
  change = true;
  if (invoke(receiver) !== 15 || invoke(receiver) !== 29) throw Error("method replacement");
  return "method cell passed";
})()
