// Reuse marked match results across collections, including the ordinary
// RegExpExec fallback after a warmed @@match site sees custom behavior.
(function () {
  const re = /(ab)?(\d+)()/y, named = /(?<n>\d+)/d;
  const subject = "ab123xyz";
  function match(re) { return subject.match(re); }
  const kept = [];
  for (let i = 0; i < 48; i++) {
    re.lastIndex = 0;
    const m = match(re);
    if (m.index !== 0 || m[0] !== "ab123" || m[1] !== "ab" || m[2] !== "123" ||
        m[3] !== "" || m.input !== subject || m.groups !== undefined || re.lastIndex !== 5)
      throw Error("captures");
    if (match(re) !== null || re.lastIndex !== 0) throw Error("sticky miss");
    kept.push(m);
  }
  const n = match(named);
  if (n.groups.n !== "123" || n.indices.groups.n !== n.indices[1]) throw Error("named");
  let calls = 0;
  re.exec = () => { calls++; return {marker: kept[0]}; };
  if (match(re).marker !== kept[0] || calls !== 1) throw Error("custom exec");
  re[Symbol.match] = () => { calls++; return 17; };
  if (match(re) !== 17 || calls !== 2) throw Error("custom match");
  return kept.map(m => m[2]).join(",");
})()
