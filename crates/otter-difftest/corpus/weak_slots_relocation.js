// Move live targets, tokens and conditional values together. Keep the
// workload small enough for collection on every allocation.
const registry = new FinalizationRegistry(() => {});
const members = new WeakSet();
const values = new WeakMap();
const roots = [];
for (let i = 0; i < 8; i++) {
  const target = { i };
  const token = {};
  registry.register(target, i, token);
  members.add(target);
  values.set(target, { token, target });
  roots.push({ target, token, ref: new WeakRef(target) });
}
if (typeof gc === "function") gc();
let count = 0;
for (const { target, token, ref } of roots) {
  const value = values.get(target);
  if (ref.deref() !== target || !members.has(target) ||
      value.target !== target || value.token !== token ||
      !registry.unregister(token) || registry.unregister(token)) {
    throw Error("weak slot identity");
  }
  count++;
}
count;
