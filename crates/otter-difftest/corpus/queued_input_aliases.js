// More than eight actuals force staging outside the inline array. Exercise
// constructor identity and aliases through nested calls and abrupt returns.
function Box(first, b, c, d, e, f, g, h, i, j, k, last) {
  const values = Array.from(arguments, (value, index) => {
    const pair = { value, index };
    if (index === 8 && typeof gc === "function") gc();
    return pair;
  });
  if (new.target !== Box || first !== last || values[11].value !== values[0].value)
    throw Error("constructor input moved");
  this.first = first;
  this.last = values[11].value;
}

let total = 0;
for (let i = 0; i < 16; i++) {
  const item = { id: i };
  const bound = Box.bind(null, item, 1, 2, 3, 4);
  const box = new bound(5, 6, 7, 8, 9, 10, item);
  try {
    [box].forEach(value => { throw value.last; });
  } catch (error) {
    if (error !== item || box.first !== error) throw Error("argument alias lost");
    total += error.id;
  }
}
console.log(total);
