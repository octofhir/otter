// Dense splice retains removed object identities through result allocation.
(() => {
  let total = 0;
  for (let run = 0; run < 60; ++run) {
    const first = { value: run };
    const second = { value: run + 1 };
    const replacement = { value: run + 2 };
    const source = [first, second, 7];
    const removed = source.splice(0, 2, replacement);
    if (removed.length !== 2 || removed[0] !== first || removed[1] !== second ||
        source[0] !== replacement || source[1] !== 7) throw Error('splice identity');
    const all = source.splice(-Infinity, Infinity);
    if (source.length !== 0 || all[0] !== replacement || all[1] !== 7) {
      throw Error('splice numeric bounds');
    }
    total += removed[0].value + removed[1].value + all[0].value;
  }
  const shared = { value: 71 };
  const large = [];
  for (let index = 0; index < 20; ++index) large.push(shared);
  const removedLarge = large.splice(0, 20, shared, shared, shared);
  if (large.length !== 3 || removedLarge.length !== 20 ||
      removedLarge[19] !== shared || removedLarge[19].value !== 71) {
    throw Error('splice large result roots');
  }
  return total;
})();
