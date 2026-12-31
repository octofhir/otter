// One step site sees empty, numeric and tagged storage, then an observable hole.
(() => {
  function collect(array) {
    const result = [];
    for (const item of array) result.push(item);
    return result.join(',');
  }
  let trace = '';
  for (let i = 0; i < 96; i++) {
    trace += collect([[], [2, -3], [1.25], ['v', undefined]][i % 4]) + '/';
  }
  let calls = 0;
  const sparse = [1, , 3];
  Object.defineProperty(sparse, 1, { get() { calls++; sparse.push(4); return 'g'; } });
  const observed = collect(sparse);
  console.log(trace.length, observed, calls, collect(new Set([5, 6])));
})();
