// Array.of must reload both the result and the next input after a trap.
const marker = { id: 41 };
const seen = [];
function Target() {
  return new Proxy({}, {
    defineProperty(object, name, descriptor) {
      seen.push(name);
      const pressure = [{}, { marker }];
      if (typeof gc === "function") gc();
      if (name !== "length" && descriptor.value !== pressure[1].marker) {
        throw Error("stale array item");
      }
      return Reflect.defineProperty(object, name, descriptor);
    }
  });
}
const result = Array.of.call(Target, marker, marker, marker);
if (result[0] !== marker || result[2] !== marker || result.length !== 3) {
  throw Error("lost result");
}
console.log(result[1].id, seen.join(","));
