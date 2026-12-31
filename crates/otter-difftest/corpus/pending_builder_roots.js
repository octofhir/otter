// Force dictionary fallback with duplicate keys and keep outer arrays live.
function parse(seed) {
  const text = '{"top":"alive' + seed + '","rows":[{"tag":"first"},[1,2,{"dup":"old","0":"index","dup":{"tail":"new"},"escaped\\u0041":[{"k":"ok"}]}]],"tail":"end"}';
  const record = JSON.parse(text);
  const mid = record.rows[1][2];
  if (record.rows[0].tag !== "first" || mid.dup.tail !== "new" ||
      mid[0] !== "index" || mid.escapedA[0].k !== "ok" ||
      Object.getPrototypeOf(mid) !== Object.prototype)
    throw new Error("lost nested JSON root");
  return record.top + record.tail;
}

function read(key) { return arguments[key]; }
async function fail(token) { throw token; }
const token = {message: "async"};
fail(token).catch(e => console.log(e === token, e.message));
console.log(parse(73), read("length"), /a(b)/.exec("ab")[1]);
