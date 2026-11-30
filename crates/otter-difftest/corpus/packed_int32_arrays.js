function make(count, bias) {
  const array = [];
  for (let i = 0; i < count; i++) array[i] = bias + i;
  return array;
}

function sum(array) {
  let result = 0;
  for (let i = 0; i < array.length; i++) result = (result + array[i]) | 0;
  return result;
}

function overwrite(array, value) {
  array[1] = value;
  return array[1];
}

function pushPop(array, value) {
  array.pop();
  array.push(value);
  return array.pop();
}

function spread(array) {
  return ((a, b, c) => [a, b, c])(...array);
}

let checksum = 0;
for (let i = 0; i < 1000; i++) {
  const array = make(16, -i);
  checksum += sum(array);
  checksum += overwrite(array, -42);
  checksum += pushPop(array, -17);
}
console.log(checksum);

const literal = () => [-2147483648, -2, 2147483647];
const wide = literal();
console.log(1 / overwrite(wide, -0), ...spread(wide), ...literal());
console.log(overwrite(wide, 4294967299), ...wide, sum(wide));

const holey = make(10, -5);
delete holey[3];
holey[12] = -0;
console.log(3 in holey, 10 in holey, 1 / holey[12], ...holey.slice(0, 4));
holey[3] = 7;
holey[10] = 11;
holey[11] = 13;
console.log(sum(holey), 1 / holey.pop());

const trimmed = make(10, -8);
trimmed.length = 5;
trimmed.unshift(-0, 0.25);
console.log(1 / trimmed[0], ...trimmed);

const object = { marker: 917 };
const spliced = make(9, -4);
const removed = spliced.splice(2, 1, object, 0.25, -0, 17);
console.log(...removed, spliced[2].marker, 1 / spliced[4], ...spliced.slice(5));
const later = make(4, -29);
later.splice(2, 2, 0.5);
console.log(...later);
