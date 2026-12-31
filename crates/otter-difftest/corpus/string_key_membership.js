// Membership may insulate an accessor, but must observe proxies and ToPropertyKey.
const proto = Object.create(null);
let reads = 0;
Object.defineProperty(proto, 'inherited', {get() { reads++; return 4; }});
const row = Object.create(proto);
row.own = undefined;
function count(row, keys) {
  let n = 0;
  for (const key of keys) if (key in row) ++n;
  return n;
}
let sum = 0;
for (let i = 0; i < 130; ++i) sum += count(row, ['own','inherited','missing']);
if (sum !== 260 || reads) throw Error('accessor observed');
delete row.own;
proto.missing = 1;
if (count(row, ['own','inherited','missing']) !== 2) throw Error('stale membership');
const log = [];
const p = new Proxy({}, {has(_, k) { log.push('has:' + k); return k === 'hit'; }});
Object.setPrototypeOf(row, p);
if (count(row, [{[Symbol.toPrimitive]() {log.push('key'); return 'hit';}}, 'other']) !== 1) throw Error('proxy result');
let error = false;
try { count(null, [{toString() { log.push('late'); }}]); } catch(e) { error = e instanceof TypeError; }
if (!error || log.join() !== 'key,has:hit,has:other') throw Error(log.join());
console.log(sum, reads, error, log.join());
