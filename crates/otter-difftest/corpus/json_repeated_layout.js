// Adjacent records exercise the parse-local shape hit and changes of layout.
const rows = JSON.parse('[{"a":"first","b":"one"},{"a":"second","b":"two"},' +
  '{"b":"three","a":"third"},{"b":"four","a":"fourth"},' +
  '{"a":0,"a":5},{"\\u0061":6,"b":7},{"a":"last","b":8},' +
  '{"0":9,"b":0},{},{},{"__proto__":1},{"__proto__":2}]');
const expected = [
  [["a","first"],["b","one"]], [["a","second"],["b","two"]],
  [["b","three"],["a","third"]], [["b","four"],["a","fourth"]],
  [["a",5]], [["a",6],["b",7]], [["a","last"],["b",8]],
  [["0",9],["b",0]], [], [], [["__proto__",1]], [["__proto__",2]]
];
if (JSON.stringify(rows.map(Object.entries)) !== JSON.stringify(expected) ||
    !rows.every(row => Object.getPrototypeOf(row) === Object.prototype)) {
  throw Error("incorrect repeated record layout");
}
console.log("verified", rows.length);
