// Change a hot operand after short calls and recover locals beyond the formals.
(function () {
  function read(box, extra, missing) {
    const a = box.value + 1, b = a + 2, c = b + 3, d = c + 4, e = d + 5;
    return [e, missing === undefined, extra === undefined, box.value, arguments.length];
  }
  function short(box) { return read(box); }
  let last;
  for (let i = 0; i < 400; i++) last = short({value: i});
  const other = {get value() { return "s"; }};
  const changed = short(other);
  const extra = read({value: 5}, {}, 17, 31);
  return JSON.stringify([last, changed, extra]);
})()
