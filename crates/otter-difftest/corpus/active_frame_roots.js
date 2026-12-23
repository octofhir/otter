// Keep a constructor, its arguments object and captured receiver live
// while a nested callback allocates and re-enters JavaScript.
class Base {
  constructor(item) {
    const args = arguments;
    const target = new.target;
    this.item = item;
    const read = () => {
      const copy = [item, { item }, ...args];
      if (typeof gc === "function") gc();
      if (args !== arguments || args[0] !== this.item || copy[2] !== item) {
        throw Error("arguments alias");
      }
      if (new.target !== target || target !== Child) throw Error("new.target");
      return copy[1].item;
    };
    if ([item].map(read)[0] !== item) throw Error("callback receiver");
    this.read = read;
  }
}

class Child extends Base {
  constructor(item) {
    const bind = () => super(item);
    if (bind() !== this || this.item !== arguments[0]) throw Error("derived this");
  }
}

const rows = Array.from({ length: 8 }, (_, id) => new Child({ id }));
console.log(rows.map(row => row.read().id).join(","));
