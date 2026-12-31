function build(stdlib, foreign, heap) {
  "use asm";
  var W = new stdlib.Uint16Array(heap);
  function get(base, i) {
    base = base | 0;
    i = i | 0;
    return W[(base + (i << 1)) >> 1] | 0;
  }
  function getLeft(base, i) {
    base = base | 0;
    i = i | 0;
    return W[((i << 1) - base) >> 1] | 0;
  }
  function put(base, i, value) {
    base = base | 0;
    i = i | 0;
    value = value | 0;
    W[(base + (i << 1)) >> 1] = value;
  }
  function cases(x) {
    x = x | 0;
    if ((x | 0) == 9) return 71;
    else if ((x | 0) == 7) return 71;
    else if ((x | 0) == 8) return 71;
    else if ((x | 0) == 11) return 101;
    return 56;
  }
  function choose(x, y) {
    x = x | 0;
    y = y | 0;
    return ((x = x + 1 | 0) ? x : (y >>> 2)) | 0;
  }
  return {get: get, getLeft: getLeft, put: put, cases: cases, choose: choose};
}
const plain = (0, eval)('(' + Function.prototype.toString.call(build).replace('"use asm";', '') + ')');
const a = new ArrayBuffer(65536), b = new ArrayBuffer(65536);
const av = new Uint16Array(a), bv = new Uint16Array(b);
for (let i = 0; i < av.length; ++i) av[i] = bv[i] = (17 * i + 123) & 65535;
const fast = build(globalThis, {}, a), slow = plain(globalThis, {}, b);
for (const x of [-2147483648,-2147483647,-1073741824,-65535,-7,-3,-2,-1,0,1,2,3,4,5,6,7,8,9,10,11,16383,32767,65531,65535,2147483646,2147483647]) {
  if (fast.cases(x) !== slow.cases(x)) throw Error("case range " + x);
  for (const i of [-2147483648,-1073741824,-16383,-3,-1,0,1,3,13,16383,32767,65535,1073741824,2147483647]) {
    if (fast.get(x,i) !== slow.get(x,i)) throw Error("right displacement " + x + " " + i);
    if (fast.getLeft(x,i) !== slow.getLeft(x,i)) throw Error("left displacement " + x + " " + i);
    if (fast.choose(x,i) !== slow.choose(x,i)) throw Error("selection " + x + " " + i);
    fast.put(x,i,x^i); slow.put(x,i,x^i);
  }
}
for(let i=0; i<av.length; i++) if(av[i]!==bv[i]) throw Error("store " + i);
if (typeof globalThis.__otterAsmLink === "function" &&
    !Function.prototype.toString.call(fast.get).includes("[native code]")) {
  throw Error("the scalar regression must exercise the native linker");
}
console.log("ok:asm-lowering");
