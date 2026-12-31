// Objects can run JS during each substitution. An abrupt completion must
// prevent the following expression from running, including after tier-up.
(function () {
  const seen = [];
  function text(a, next) { return `(${a}).${next()}🙂`; }
  for (let i=0; i<100; ++i) {
    if (text(i, () => true) !== "(" + i + ").true🙂") throw Error("numeric");
  }
  const first = { [Symbol.toPrimitive](hint) { seen.push(hint); return 7n; } };
  const second = () => { seen.push("next"); return {toString() { seen.push("second"); return "X"; }}; };
  if (text(first, second) !== "(7).X🙂" || seen.join() !== "string,next,second") throw Error("order");
  let calls = 0;
  try { text(Symbol(), () => ++calls); throw Error("missing throw"); }
  catch (err) { if (!(err instanceof TypeError) || calls) throw err; }
  return seen.join();
})()
