// Each step allocates before the previous result reaches the output array.
const items = Iterator.from([2, 4, 6, 8]).map(n => ({ n, tag: [n + 1] })).toArray();
const zipped = Iterator.zip([items, [1, 2]], { mode: "longest", padding: [null, 3] });
const rows = zipped.map(([item, index]) => item.n + item.tag[0] + index).toArray();
const rest = Iterator.concat([1], [2, 3]).flatMap(n => [n, n + 4]).toArray();
console.log(rows.join(","), rest.join(","));
