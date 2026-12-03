// Native targets still use observable @@hasInstance and live prototype links.
function check(x, C) { return x instanceof C; }
const nested = Object.create(Map.prototype);
const plain = {a: 1};
let sum = 0;
for (let i = 0; i < 160; ++i) {
  sum += check(plain, Date) + check(plain, Map) + check(plain, Set) + check(nested, Map);
}
if (sum !== 160) throw Error('ordinary lookup');
Object.setPrototypeOf(plain, Date.prototype);
if (!check(plain, Date)) throw Error('mutated chain');
let calls = 0;
try {
  Object.defineProperty(Map, Symbol.hasInstance, {configurable:true, get() {
    calls++; return function(x) { calls++; return x === 9; };
  }});
  if (!check(9, Map) || check(nested, Map)) throw Error('overridden native handler');
} finally { delete Map[Symbol.hasInstance]; }
if (calls !== 4 || !check(nested, Map)) throw Error('handler count');
const revoked = Proxy.revocable({}, {});
revoked.revoke();
let throws = false;
try { check(revoked.proxy, Set); } catch (e) { throws = e instanceof TypeError; }
if (!throws) throw Error('revoked');
console.log(sum, calls, throws);
