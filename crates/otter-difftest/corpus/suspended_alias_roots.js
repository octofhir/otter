// A suspended frame, a pending generation and the current drain share an object.
const results = [];
function* steps(x) {
  const aliases = [x, x];
  yield aliases[0];
  return aliases[1];
}
async function resume(x) {
  const it = steps(x);
  const first = it.next().value;
  await Promise.resolve(x);
  const last = it.next().value;
  if (first !== x || last !== x) throw Error("stale generator value");
  results.push(last.id);
}
const shared = { id: 17 };
Promise.all([resume(shared), resume(shared)]).then(() => {
  queueMicrotask(() => console.log(results.join(",")));
});
