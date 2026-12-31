// Reuse constructor layouts, append transitions and literal caches across moves.
function Row(item) {
  this.item = item;
  this.values = [1, 2, 3, 4];
}

function build(item) {
  const row = new Row(item);
  row.alias = item;
  row.values[1] = item;
  row.match = /row:(\d+)/.exec("row:" + item.id);
  return row;
}

const original = Row.prototype;
const rows = [];
for (let i = 0; i < 12; ++i) {
  if (i === 4) Row.prototype = { updated: true };
  if (i === 8) Row.prototype = original;
  rows.push(build({ id: i }));
}

let sum = 0;
for (const row of rows) {
  const id = row.item.id;
  if (row.alias !== row.item || row.values[1] !== row.item) throw Error("alias");
  if ((Object.getPrototypeOf(row) === original) !== (id < 4 || id >= 8)) {
    throw Error("prototype");
  }
  if (row.match[1] !== String(id)) throw Error("capture");
  sum += id;
}
console.log(sum);
