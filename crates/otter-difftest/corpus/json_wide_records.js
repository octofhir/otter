// Repeated layouts straddling the transition budget, including observable key order.
function verify(size) {
  const fields = Array.from({length:size}, (_, i) => '"field' + i + '":' + (i + 1));
  const row = '{' + fields.join(',') + '}';
  const text = '[' + Array(5).fill(row).join(',') + ']';
  const records = JSON.parse(text);
  if (JSON.stringify(records) !== text) throw Error('round trip ' + size);
  records[0]['field' + (size - 1)] = 'wide';
  if (records[1]['field' + (size - 1)] !== size) throw Error('alias');
  const irregular = JSON.parse('[' + row + ',{' + fields.join(',') + ',"0":6,"field1":null}]');
  if (Object.keys(irregular[1])[0] !== '0' || irregular[1].field1 !== null) throw Error('order');
  return records.length + ':' + Object.keys(records[1]).length;
}
console.log([8, 9, 16, 32, 33].map(verify).join(','));
