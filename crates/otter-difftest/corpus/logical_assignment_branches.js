// A logical assignment saves the original reference, reads once and only
// evaluates the RHS and setter when the branch requires it.
function exerciseLogicalAssignment() {
  var saved = 5;
  var saved = 0 || saved;
  var saved = true && saved;
  var saved = null ?? saved;
  if (saved !== 5) throw new Error("initializer clobbered its binding");
  function choose(flag) {
    let a = 2, b = 3;
    var x = 4;
    var x = flag ? (a = x + 1) : (b = x + 2);
    let y = flag ? x : a;
    return x * 1000 + y * 100 + a * 10 + b;
  }
  if (choose(true) !== 5553 || choose(false) !== 6226)
    throw new Error("conditional lost a binding write");
  let trace = "";
  let value;
  const obj = {
    get x() { trace += "g"; return value; },
    set x(v) { trace += "s"; value = v; }
  };
  function key() { trace += "k"; return "x"; }
  function rhs() { trace += "r"; return 17; }
  function check(result, expected, effects) {
    if (result !== expected || value !== expected || trace !== effects)
      throw new Error("logical assignment " + trace);
    trace = "";
  }
  value = 0;
  check(obj[key()] ??= rhs(), 0, "kg");
  check(obj[key()] &&= rhs(), 0, "kg");
  check(obj[key()] ||= rhs(), 17, "kgrs");
  check(obj[key()] ||= rhs(), 17, "kg");
  check(obj[key()] &&= rhs(), 17, "kgrs");
  value = null;
  check(obj[key()] ??= rhs(), 17, "kgrs");
  value = undefined;
  check(obj[key()] ??= (value || rhs()), 17, "kgrs");
  let local;
  const named = local ??= function() {};
  if (named !== local || named.name !== "local") throw new Error("inferred name");
  console.log(value, named.name);
}
exerciseLogicalAssignment();
