// A builtin re-enters JS with a pending outer call. Keep an argument,
// a thrown object and an iterator result live across nested collections.
function collect() {
  if (typeof gc === "function") gc();
}
function run(first, second) {
  let visits = 0;
  const result = [first, second].map((item, index) => {
    try {
      return Array.from([item], value => {
        collect();
        if (index === 0) throw { value };
        return value;
      })[0];
    } catch (error) {
      collect();
      if (error.value !== item) throw Error("lost thrown reference");
      return error.value;
    } finally {
      visits++;
      collect();
    }
  });
  if (visits !== 2 || result[0] !== first || result[1] !== second) {
    throw Error("lost callback state");
  }
  return result[0].id + result[1].id;
}
run({ id: 19 }, { id: 23 });
