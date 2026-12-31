function scan(text) {
  let total = 0;
  for (let i = 0; i < text.length; ++i) {
    total = (total + text.charCodeAt(i)) | 0;
  }
  return total;
}

const text = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".repeat(8192);
const wide = "hello\ud83d\ude00\u4e16\u754c".repeat(32768);
function engineKernel() {
  return scan(text) ^ scan(wide);
}
