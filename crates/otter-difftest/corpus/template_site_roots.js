// Repeated evaluation reuses both frozen arrays, not another site with equal text.
function tag(parts) {
  return parts;
}
function site(value) {
  return tag`a\n${value}b`;
}
let initial = site(0);
let raw = initial.raw;
let matches = 0;
for (let i = 0; i < 32; ++i) {
  const next = site({ i });
  if (next === initial && next.raw === raw) ++matches;
}
const other = tag`a\n${0}b`;
console.log(matches, other !== initial, Object.isFrozen(initial), Object.isFrozen(raw));
console.log(initial[0] === 'a\n', raw[0] === 'a\\n', initial[1]);
