// Links constructed by the well-known symbol and callable installers.
function verify(fn, tag) {
  const proto = Object.getPrototypeOf(fn);
  if (proto[Symbol.toStringTag] !== tag || proto.constructor.name !== tag ||
      proto.constructor.prototype !== proto || Object.getPrototypeOf(proto.constructor) !== Function)
    throw new Error("broken function kind " + tag);
}

function* gen() { yield 11; }
async function task() {}
async function* stream() { yield 17; }
verify(gen, "GeneratorFunction");
verify(task, "AsyncFunction");
verify(stream, "AsyncGeneratorFunction");
const g = gen();
const a = stream();
if (g[Symbol.iterator]() !== g || a[Symbol.asyncIterator]() !== a)
  throw new Error("shared iterator prototype");
const iterators = [[1].values(), new Map().keys(), new Set().keys(), "hi"[Symbol.iterator]()];
for (const it of iterators) {
  if (it[Symbol.iterator]() !== it || typeof it.next !== "function")
    throw new Error("lost iterator method");
}
const bytes = new Uint8Array([0, 5, 255]);
if (bytes[Symbol.iterator] !== bytes.values || bytes.map(x => x + 1)[1] !== 6 ||
    bytes.byteLength !== 3 || Promise[Symbol.species] !== Promise)
  throw new Error("typed array or species");
const legacy = Object.getOwnPropertyDescriptor(RegExp, "input");
if (legacy.get.name !== "get input" || legacy.set.name !== "set input")
  throw new Error("unpaired accessors");
if (Object.getOwnPropertyDescriptor(Date.prototype, Symbol.toPrimitive).writable)
  throw new Error("Date method attributes");
console.log(g.next().value, /x/[Symbol.match]("x")[0], bytes.toHex());
