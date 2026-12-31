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
  const source = new BigInt64Array([77n, 2n, 3n, 5n, 88n]);
  const nums = new BigInt64Array(source.buffer, 8, 3).toReversed();
  const replaced = nums.with(-1, {valueOf() {
    nums[1] = -3n;
    return 7n;
  }});
  const sorted = replaced.toSorted((a, b) => {
    replaced[0] = 99n;
    return a < b ? -1 : a > b ? 1 : 0;
  });
  if (source[2] !== 3n || replaced[0] !== 99n || replaced[2] !== 7n ||
      sorted[0] !== -3n || sorted[1] !== 5n || sorted[2] !== 7n)
    throw new Error("typed array copy lost its source or destination");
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
