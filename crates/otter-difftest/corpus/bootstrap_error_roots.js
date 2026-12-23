// Repeated allocations must preserve the identity of both sides of each
// constructor link and of the shared restricted Function accessors.
const classes = [
  Error, TypeError, RangeError, SyntaxError,
  ReferenceError, URIError, EvalError, AggregateError
];
for (const C of classes) {
  const err = C === AggregateError ? new C([1, 2], C.name) : new C(C.name);
  if (!(err instanceof Error) || !(err instanceof C) || err.constructor !== C ||
      Object.getPrototypeOf(err) !== C.prototype || err.message !== C.name ||
      err.name !== C.name) throw err;
  if (C !== Error && Object.getPrototypeOf(C) !== Error)
    throw new Error("wrong native error base");
}
const a = Object.getOwnPropertyDescriptor(Function.prototype, "caller");
const b = Object.getOwnPropertyDescriptor(Function.prototype, "arguments");
if (typeof a.get !== "function" || a.get !== b.get || a.set !== b.set || a.get !== a.set)
  throw new Error("restricted accessors lost their shared thrower");

Error.prepareStackTrace = (_, sites) => sites[0].getFunctionName();
function capture() { return new Error("trace").stack; }
console.log(classes.length, capture(), Symbol.iterator.description);
