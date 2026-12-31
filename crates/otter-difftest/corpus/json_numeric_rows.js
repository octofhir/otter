// A numeric prefix can finish a dense row or precede allocating children.
const source = '[[1,2],[-0,1e2,3.5],[],[4,5,{"key":"value"},"six",null],[7,8]]';
const kept = [];
for (let i = 0; i < 12; i++) {
  const rows = JSON.parse(source);
  if (!Object.is(rows[1][0], -0) || rows[1][1] !== 100 || rows[1][2] !== 3.5)
    throw Error("numeric representation");
  rows[0][0] = i;
  delete rows[4][0];
  rows[4].push(rows[3][2]);
  kept.push(rows);
}
for (let i = 0; i < kept.length; i++) {
  const [first, , empty, mixed, last] = kept[i];
  if (first[0] !== i || first[1] !== 2 || empty.length || 0 in last ||
      last[1] !== 8 || last[2] !== mixed[2] || last[2].key !== "value" ||
      mixed[0] !== 4 || mixed[1] !== 5 || mixed[3] !== "six" || mixed[4] !== null)
    throw Error("row contents after mutation");
}
console.log("json-numeric-rows", kept.length, JSON.stringify(kept[0]));
