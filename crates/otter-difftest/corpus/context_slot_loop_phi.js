(() => {
  function build(count, hook) {
    let index = 0;
    let text = "prefix:";
    const read = () => [index, text];
    while (index < count) {
      text += String.fromCharCode(97 + (index & 3));
      index++;
      if (hook && index === 2) hook(read, value => { text = value; });
    }
    return read;
  }
  for (let i = 0; i < 560; ++i) {
    const read = build(19);
    const [end, text] = read();
    if (end !== 19 || text !== "prefix:abcdabcdabcdabcdabc") {
      throw Error("merged context slots");
    }
  }
  const [end, text] = build(5, (read, reset) => {
    const [index, prefix] = read();
    if (index !== 2 || prefix !== "prefix:ab") throw Error("stale context");
    reset("updated:");
  })();
  if (end !== 5 || text !== "updated:cda") throw Error("callback write");
  const [count, long] = build(4000)();
  if (count !== 4000 || long !== "prefix:" + "abcd".repeat(1000)) {
    throw Error("loop entry");
  }
  function osr(count) {
    let index = 0;
    let text = "é";
    const read = () => [index, text];
    while (index < count) {
      text += String.fromCharCode(97 + (index & 3));
      ++index;
    }
    return read();
  }
  const [resumed, suffix] = osr(4096);
  if (resumed !== 4096 || suffix !== "é" + "abcd".repeat(1024)) {
    throw Error("captured context on OSR entry");
  }
  console.log(end, text, count, resumed);
})();
