const definition = "function named() { return named.toString() + 'λ'; }";
const program = "(" + definition + ")()";
const expected = definition + "λ";
if (eval(program) !== expected || (0, eval)(program) !== expected) {
  throw new Error("linked eval lost source text");
}

globalThis.heapForAsmSource = new ArrayBuffer(65536);
new Uint8Array(heapForAsmSource)[12] = 203;
const builtinLinker = globalThis.__otterAsmLink;
let offers = 0;
globalThis.__otterAsmLink = (...args) => {
  offers++;
  return builtinLinker(...args);
};
const linked = (0, eval)(`
  (function Bytes(stdlib, foreign, heap) {
    "use asm";
    var view = new stdlib.Uint8Array(heap);
    function get(index) { index = index | 0; return view[index] | 0; }
    return { get: get };
  })(globalThis, {}, heapForAsmSource)
`);
globalThis.__otterAsmLink = builtinLinker;
if (offers !== 1 || linked.get(12) !== 203 || linked.get(-1) !== 0 ||
    !Function.prototype.toString.call(linked.get).includes("[native code]")) {
  throw new Error("evaluated asm module did not link");
}
console.log("ok:asm-eval-source");
