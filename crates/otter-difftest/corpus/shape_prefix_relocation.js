// Grow a shared key table, branch at its first allocation and cross its capacity.
(() => {
  const seed = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
  const symbol = Symbol("branch");
  const prefix = [];
  for (let i = 0; i < 17; i++) {
    const source = JSON.parse(JSON.stringify(seed + i));
    prefix.push(source.slice(8, 39) + ":" + i);
  }
  function record(count, last) {
    const obj = {};
    for (let i = 0; i < count; i++) obj[prefix[i]] = i;
    obj[last] = count;
    return obj;
  }
  const whole = record(17, symbol);
  const branch = record(8, "branch");
  const fork = record(8, symbol);
  if (typeof gc === "function") gc();
  let sum = 0;
  for (const [obj, count, last] of [[whole, 17, symbol], [branch, 8, "branch"], [fork, 8, symbol]]) {
    const keys = Reflect.ownKeys(obj);
    if (keys.length !== count + 1 || keys[count] !== last || obj[last] !== count) {
      throw Error("wrong branch");
    }
    for (let i = 0; i < count; i++) {
      const expected = seed.slice(8, 39) + ":" + i;
      if (keys[i] !== expected || obj[expected] !== i) throw Error("lost prefix");
      sum += obj[expected];
    }
  }
  return sum;
})();
