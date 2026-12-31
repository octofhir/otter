// Consecutive objects change value types, layout, spelling and nesting.
// Shape feedback used by compiled readers must also see grouped births.
(function () {
  function read(row) { return row.x + ":" + row.y; }
  const source = '[{"x":1,"y":"one"},{"x":2,"y":"two"},{"x":true,"y":null},' +
    '{"x":"new","y":12},{"x":false,"y":"π"},{"x":-0.0,"y":"\\uD800"},' +
    '{"x":{"x":3,"y":4},"y":5},{"x":6,"y":[7]},' +
    '{"y":"first","x":0},{"y":"middle","x":2,"y":"last"},' +
    '{"xy":42,"x":41},{"\\u0078":8,"y":9}]';
  for (let i=0; i<50; i++) {
    const rows = JSON.parse(source);
    if (read(rows[0]) !== "1:one" || read(rows[3]) !== "new:12" ||
        rows[4].y !== "π" || !Object.is(rows[5].x,-0) || rows[5].y.charCodeAt(0) !== 0xd800 ||
        rows[6].x.y !== 4 || rows[7].y[0] !== 7 ||
        Object.keys(rows[9]).join() !== "y,x" || rows[9].y !== "last" ||
        rows[10].xy !== 42 || rows[11].x !== 8)
      throw Error("record fields");
  }
  for (const tail of ['{"x":01,"y":2}', '{"x":"a","y":falsee}', '{"x":2 ,"y":3,}']) {
    try { JSON.parse('[{"x":1,"y":1},' + tail + ']'); }
    catch (e) { if (e instanceof SyntaxError) continue; }
    throw Error("grammar");
  }
  return "records";
})()
