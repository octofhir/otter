// Alternate literal kinds while replacing a global binding with newly allocated records.
let current = { value: 0 };
function Record() {}
Record.prototype = { label: 'record' };
function update(value) {
  const prior = current;
  current = new Record();
  current.value = value;
  current.text = current.label + ':' + typeof value + ':' + value;
  return prior.text;
}
update(517);
console.log(update(1234.125), update(9007199254740993n));
console.log(update('literal'), update(517), current.text);
console.log(current instanceof Record, globalThis.current === undefined);
