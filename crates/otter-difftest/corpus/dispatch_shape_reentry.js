// A caller keeps live operands while coercion rebuilds the receiver's shape.
// An abrupt completion must neither replay the call nor commit its result.
function exercise() {
  let calls = 0;
  let result = 0;
  const receiver = {};
  const token = {id: 42};
  const operand = {
    valueOf() {
      const n = ++calls;
      receiver["field" + n] = {token, n};
      Object.setPrototypeOf(receiver, {n});
      if (n === 3) throw receiver.field2;
      return receiver.n;
    }
  };
  for (let i = 1; i <= 5; ++i) {
    try {
      result = result + operand;
    } catch (error) {
      if (error !== receiver.field2 || result !== 3) throw error;
    }
    if (receiver["field" + i].token !== token || receiver.n !== i)
      throw new Error("stale receiver or field");
  }
  Object.freeze(receiver);
  if (calls !== 5 || result !== 12 || receiver.field1.token !== token)
    throw new Error("incorrect call completion");
  console.log(calls, result, receiver.n, receiver.field5.token.id);
}
exercise();
