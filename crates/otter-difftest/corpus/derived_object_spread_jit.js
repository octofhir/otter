const symbol = Symbol("kept");
class Base {
  constructor(value = {}) {
    this.data = value;
  }
}
class Derived extends Base {
  constructor(value) {
    super(value && typeof value.number === "number" ? { ...value, number: String(value.number) } : value);
    this.ready = true;
  }
}

let copies = 0;
const source = {
  number: 17,
  get token() { copies++; return "value"; },
  [symbol]: 42,
};
for (let i = 0; i < 256; i++) {
  const empty = new Derived();
  const full = new Derived(source);
  if (!full.ready || Object.keys(empty.data).length !== 0) throw Error("constructor");
  if (full.data.number !== "17" || full.data[symbol] !== 42 || full.data.token !== "value")
    throw Error("spread values");
  if (Object.keys(full.data).join(",") !== "number,token" ||
      Object.getPrototypeOf(full.data) !== Object.prototype) throw Error("spread key semantics");
}
if (copies !== 256) throw Error("spread getter replay");
console.log("derived spread", copies);
