// Insertion-order cursors survive growth, removal of their last element,
// compaction, clear and reentrant mutation. Completed iterators stay done.
(function () {
  for (const make of [() => new Map(), () => new Set()]) {
    const c = make();
    const put = k => c instanceof Map ? c.set(k, k) : c.add(k);
    const pinned = {id: 1};
    put(pinned);
    for (let i = 0; i < 12; ++i) put(i);
    const early = c.keys(), late = c.keys();
    if (early.next().value !== pinned) throw Error("first");
    for (let i = 0; i < 7; ++i) late.next();
    for (let pass = 0; pass < 10; ++pass) {
      for (let i = 0; i < 12; ++i) {
        if (!c.delete(i)) throw Error("missing key");
        put(i);
      }
    }
    if (c.size !== 13 || !c.has(pinned)) throw Error("surviving key");
    for (const iter of [late, early]) {
      if (iter.next().value !== 0 || iter.next().value !== 1) throw Error("moved cursor");
    }
    c.clear();
    put("after clear");
    if (early.next().value !== "after clear" || late.next().value !== "after clear") throw Error("clear");
    if (!early.next().done) throw Error("end");
    put("after end");
    if (!early.next().done || late.next().value !== "after end") throw Error("sticky end");
    const seen = [];
    c.forEach((v, k) => {
      seen.push(k);
      if (k === "after clear") {
        c.clear();
        put("reentrant");
      }
    });
    if (seen.join() !== "after clear,reentrant") throw Error("reentrant visit");
  }
  return "ordered";
})()
