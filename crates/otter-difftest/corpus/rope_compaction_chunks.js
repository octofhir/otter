// Deep append/prepend ropes compact whole nested chunks, retaining old aliases.
(() => {
  const seed = 'abcdefghijklmnopqrstuvwxyz0123456789';
  const chunks = [];
  const aliases = [];
  let left = seed;
  let right = seed;
  for (let i = 0; i < 600; i++) {
    const unit = String.fromCharCode(i & 1 ? 0xd800 + (i & 0xff) : 0xe9);
    const chunk = (seed + unit) + seed.slice(3, 29);
    chunks.push(chunk);
    left += chunk;
    right = chunk + right;
    if (i === 252 || i === 508) aliases.push([i + 1, left, right]);
  }
  if (left !== seed + chunks.join('') || right !== chunks.slice().reverse().join('') + seed) {
    throw Error('compacted chunk order changed');
  }
  for (const alias of aliases) {
    const prefix = chunks.slice(0, alias[0]);
    if (alias[1] !== seed + prefix.join('') || alias[2] !== prefix.reverse().join('') + seed) {
      throw Error('earlier rope alias changed');
    }
  }
  console.log('rope chunks', left.length + right.length);
})();
