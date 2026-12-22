// The earlier map's key is reachable only through the later map's value.
// Re-read the intermediate key after each collection to exercise rehashing.
const tail = new WeakMap();
const head = new WeakMap();
const first = {};
function link() {
  const middle = {};
  tail.set(middle, { answer: 42 });
  head.set(first, middle);
}
link();
let total = 0;
for (let pass = 0; pass < 3; pass++) {
  if (typeof gc === "function") gc();
  total += tail.get(head.get(first)).answer;
}
if (total !== 126) throw new Error("lost weak map chain");
total;
