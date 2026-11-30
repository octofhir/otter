// Replacing and restoring @@species must select the live getter each time.
(() => {
  const descriptor = Object.getOwnPropertyDescriptor(RegExp, Symbol.species);
  const separator = /(x)|(y)/g;
  separator.lastIndex = 2;
  const split = () => JSON.stringify("axyb".split(separator, 6));
  const original = split();
  let calls = 0;
  Object.defineProperty(RegExp, Symbol.species, {
    configurable: true,
    get() {
      calls++;
      return RegExp;
    },
  });
  const custom = split();
  Object.defineProperty(RegExp, Symbol.species, descriptor);
  const restored = split();
  const astral = "a😀b".split(/(?:)/u).join("|");
  if (calls !== 1 || original !== custom || custom !== restored ||
      original !== '["a","x",null,"",null,"y"]' ||
      astral !== "a|😀|b" || separator.lastIndex !== 2) {
    throw new Error("incorrect RegExp split or species dispatch");
  }
  // SpeciesConstructor uses the intrinsic even after the global is replaced.
  const ctor = RegExp;
  separator.extra = true;
  let shadowed;
  try {
    Object.defineProperty(ctor, Symbol.species, {configurable: true, value: null});
    globalThis.RegExp = function WrongConstructor() {
      throw new Error("looked up the global RegExp");
    };
    shadowed = split();
  } finally {
    globalThis.RegExp = ctor;
    Object.defineProperty(ctor, Symbol.species, descriptor);
  }
  if (shadowed !== original) throw new Error("incorrect default split constructor");
  return original + astral;
})();
