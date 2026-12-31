function wrapping(base, value) {
  return (base + (value << 33)) | 0;
}
function checked(base, value) {
  return base + (value << -1);
}
function checkedSub(base, value) {
  return base - (value >> 35);
}
function bitWords(base, value) {
  return ((base ^ (value << 6)) + (base & (value >> 9)) + ((value << 4) | base)) | 0;
}
function words(words16, words32, position, count) {
  var value = 0;
  while (count > 0) {
    var base = words32[0] | 0;
    var next = ((base + (position << 1)) | 0) >> 1;
    if (next < 0) return value;
    var old = words16[next] | 0;
    words16[next] = (old + 7) | 0;
    value = (value + old) | 0;
    position = ((position + 1) & 31) | 0;
    count = (count - 1) | 0;
  }
  return value;
}
var words16 = new Int16Array(96), words32 = new Int32Array(2);
var acc = 0;
for (var i = 0; i < 8000; i++) {
  words32[0] = i & 30;
  acc = (acc + wrapping(i - 4000, i >> 3) + checked(i, i & 6) +
         checkedSub(i, -i) + bitWords(i, -(i ^ 635)) +
         words(words16, words32, i & 31, 19)) | 0;
}
console.log(acc, checked(-2147483648, 1), checked(2147483647, 1),
            checkedSub(2147483647, -8), wrapping(-17, -2147483647),
            words16[8], words16[48]);
