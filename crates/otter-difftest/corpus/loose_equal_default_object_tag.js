// A default object tag is observable as a value, even if equality never
// materializes it. Prototype and receiver mutations must retire the proof.
function equal(left, right) {
  return left == right;
}

function check(result, message) {
  if (!result) throw new Error(message);
}

const sentinel = {};
const inherited = Object.create(sentinel);
let hits = 0;
for (let i = 0; i < 5000; ++i) {
  check(equal(sentinel, sentinel), "object identity");
  check(!equal("token", sentinel), "object vs different string");
  check(equal(sentinel, "[object " + "Object]"), "default spelling");
  check(equal("[object Object]", inherited), "ordinary chain");
  check(!equal(sentinel, 1n) && !equal(false, sentinel), "number conversion");
}
Object.defineProperty(sentinel, Symbol.toStringTag, {
  configurable: true,
  get() { ++hits; return "Sentinel"; },
});
check(equal("[object Sentinel]", sentinel), "receiver tag");
check(equal(inherited, "[object Sentinel]"), "inherited tag");
check(hits === 2, "tag getter count");
delete sentinel[Symbol.toStringTag];
check(equal(sentinel, "[object Object]"), "removed tag");

const oldValueOf = Object.prototype.valueOf;
Object.prototype.valueOf = function () {
  ++hits;
  return this === sentinel ? 42 : oldValueOf.call(this);
};
check(equal(sentinel, "42"), "changed prototype protocol");
check(!equal(sentinel, null), "null never invokes conversion");
check(hits === 3, "valueOf invocation count");
Object.prototype.valueOf = oldValueOf;
check(equal(sentinel, "[object Object]"), "restored prototype protocol");

const other = {
  [Symbol.toPrimitive](hint) {
    check(hint === "default", "coercion hint");
    for (let i = 0; i < 16; ++i) ({ payload: ["allocation", i] });
    return "[object " + "Other]";
  },
};
function text() {
  return ["[object", "Other]"].join(" ");
}
for (let i = 0; i < 300; ++i) {
  check(equal(other, text()) && equal(text(), other), "live string across coercion");
}
const revoked = Proxy.revocable([], {});
revoked.revoke();
try {
  Object.prototype.toString.call(revoked.proxy);
  throw new Error("expected revoked proxy rejection");
} catch (error) {
  check(error instanceof TypeError, "revoked proxy type check");
}
console.log("ok:loose-object-tag", hits);
