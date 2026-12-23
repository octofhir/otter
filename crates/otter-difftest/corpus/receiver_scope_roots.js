// Every receiver below acquires new storage while a younger input is pending.
function check(seed) {
  const token = {seed};
  const parent = {token};
  const o = Object.create(parent, {
    first: {value: token, enumerable: true},
    second: {get() { return this.first; }},
    third: {value: {token}}
  });
  const rx = /x/g;
  rx.extra = token;
  const set = new Set();
  set.extra = rx;
  const nums = new BigInt64Array([2n, 3n, 5n]).toReversed();
  nums.extra = set;
  const err = new TypeError({toString() { return "message:" + o.third.token.seed; }});
  Object.setPrototypeOf(o, {next: token});
  Object.freeze(o);
  if (o.second !== token || o.next !== token || o.third.token !== token ||
      nums.extra.extra.extra !== token || nums[0] !== 5n || nums[2] !== 2n ||
      !Object.isFrozen(o) || err.message !== "message:" + seed)
    throw new Error("receiver or pending value changed");
  return err.message;
}

console.log(check(73));
