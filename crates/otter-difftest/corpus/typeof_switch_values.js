function classify(value, expose) {
  let spelling = typeof value;
  if (expose) return spelling;
  switch (spelling) {
    case 'object': return 1;
    case 'number': return 2;
    case 'string': return 3;
    case 'boolean': return 4;
    case 'function': return 5;
    case 'undefined': return 6;
    case 'symbol': return 7;
    case 'bigint': return 8;
    default: return 9;
  }
}
const x = [null, 3.5, 'data', true, () => 0, undefined, Symbol('s'), 123n];
let total = 0;
for (let i = 0; i < 2200; ++i) total += classify(x[i % 5], i < 0);
const names = x.map(v => classify(v, true)).join(',');
if (names !== 'object,number,string,boolean,function,undefined,symbol,bigint') throw Error(names);
const proxy = Proxy.revocable(() => {}, {get() { throw Error('unexpected get'); }});
proxy.revoke();
const obj = Proxy.revocable({}, {get() { throw Error('unexpected get'); }});
obj.revoke();
if (classify(proxy.proxy, true) !== 'function' || classify(obj.proxy, false) !== 1) throw Error('proxy');
for (let i = 0; i < x.length; i++) if (classify(x[i], false) !== i + 1) throw Error(i);
console.log(total, names);
