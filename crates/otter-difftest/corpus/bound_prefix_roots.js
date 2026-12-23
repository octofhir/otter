// Aliased objects occur on both sides of the inline argument limit.
// Only the bound functions retain the original receiver and arguments.
function capture() {
  return [this, ...arguments];
}
function make() {
  const owner = { id: 73 };
  const child = { owner };
  const unit = String.fromCharCode(255);
  const first = capture.bind(owner, child, unit, child);
  const second = first.bind(null, owner, child, unit, owner, child);
  return second.bind({ id: 0 }, child, owner);
}
const bound = make();
for (let i = 0; i < 12; ++i) {
  const tail = { i };
  const row = bound(tail);
  if (row.length !== 12 || row[0].id !== 73 || row[1].owner !== row[0] ||
      row[2] !== '\xff' || row[6] !== row[2] || row[11] !== tail ||
      row[1] !== row[3] || row[3] !== row[5] || row[5] !== row[8] ||
      row[8] !== row[9] || row[0] !== row[4] || row[4] !== row[7] ||
      row[7] !== row[10]) {
    throw Error('bound prefix lost a root');
  }
}
console.log(bound().length, bound()[0].id, bound()[2].charCodeAt(0));
