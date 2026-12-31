// FNV-1a over UTF-16 code units or over bytes. Serialize structured output
// consistently. Warm throughput excludes validation, which is timed separately.
function fingerprint(value) {
  const array = value instanceof Uint8Array;
  const input = array || typeof value === "string" ? value : JSON.stringify(value);
  let hash = 2166136261;
  for (let i = 0; i < input.length; i++) {
    hash = Math.imul(hash ^ (array ? input[i] : input.charCodeAt(i)), 16777619);
  }
  return input.length + ":" + (hash >>> 0).toString(16);
}
