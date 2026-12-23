// The direct join path reloads both young inputs after allocating its output.
function check(prefix, sep, suffix) {
  const values = [prefix, null, suffix, undefined, ""];
  const text = values.join(sep);
  const expected = prefix + sep + sep + suffix + sep + sep;
  if (text !== expected) throw Error("wrong joined string");
  return text.length;
}
let total = 0;
for (let i = 1; i <= 5; i++) {
  const left = ("é" + i).repeat(35);
  const right = ("a" + i).repeat(47);
  total += check(left, "", right);
  total += check(left + right, left.slice(i, i + 8), right);
  total += check(left, right + "\ud800", "字" + right);
}
console.log(total);
