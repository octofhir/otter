// Keep the only reference to each new child in a previously allocated
// parent's own field. Further allocations can move the child between reads.
function publish(parent, child) { parent.next = child; }
const parent = { next: null };
const peer = { next: null };
for (let i = 0; i < 2500; i++) publish(parent, i & 1 ? peer : null);
let checksum = 0;
for (let i = 1; i <= 80; i++) {
  publish(parent, { value: i });
  publish(peer, { value: -i });
  publish(peer, parent);
  checksum += peer.next.next.value;
}
publish(parent, null);
console.log(checksum, peer.next === parent, parent.next);
