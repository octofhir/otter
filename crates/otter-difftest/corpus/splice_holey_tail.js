// Moving a hole keeps it absent. Equal-length replacement keeps the tail intact.
(() => {
  const end = {value: 8};
  const array = [0, 1, 2, 3, end];
  delete array[0];
  delete array[3];
  const removed = array.splice(1, 1, "A", "B");
  if (removed[0] !== 1 || 0 in array || 4 in array || array[5] !== end) {
    throw new Error("splice growth lost a hole or an object");
  }
  array.splice(1, 2, "C");
  const replaced = array.splice(1, 1, end);
  if (replaced[0] !== "C" || 0 in array || 3 in array ||
      array[1] !== end || array[4] !== end) throw new Error("incorrect splice");
  const holes = array.splice(2, 2);
  if (holes[0] !== 2 || 1 in holes || holes.length !== 2) throw new Error("removed hole");
  return array.length + end.value;
})();
