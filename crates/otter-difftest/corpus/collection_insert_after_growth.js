function check(condition) {
  if (!condition) throw new Error("collection membership or insertion order");
}

const objects = Array.from({ length: 144 }, (_, index) => ({ index }));
const map = new Map();
const set = new Set();
for (const object of objects) {
  map.set(object, { index: object.index });
  set.add(object);
  check(map.has(objects[0]) && set.has(objects[0]));
}

for (const object of objects) {
  map.set(object, map.get(object).index + 1);
  set.add(object);
}
check(map.size === objects.length && set.size === objects.length);
check(!map.has({ index: 0 }) && !set.has({ index: 0 }));
check(map.delete(objects[0]) && set.delete(objects[0]));
map.set(objects[0], 901);
set.add(objects[0]);
check([...map.keys()][0] === objects[1] && [...set][0] === objects[1]);

for (const key of [-0, NaN, 0, Number("nan"), "prefix-é", ["prefix", "é"].join("-")]) {
  map.set(key, key);
  set.add(key);
}
check(map.size === objects.length + 3 && set.size === objects.length + 3);
check(map.get(+0) === 0 && Number.isNaN(map.get(NaN)) && set.has(-0));
check(map.get("prefix-é") === "prefix-é" && set.has("prefix-é"));
check(map.get(objects[0]) === 901 && map.get(objects[143]) === 144);
console.log("collection growth", map.size, set.size);
