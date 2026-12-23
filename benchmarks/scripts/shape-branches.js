// Each record shares eight keys, branches, and crosses the first table's capacity.
function engineKernel() {
  const keys = [];
  for (let i = 0; i < 17; i++) keys.push("field" + i);
  let checksum = 0;
  for (let n = 0; n < 800; n++) {
    const obj = {};
    for (let i = 0; i < 8; i++) obj[keys[i]] = i;
    const branch = "branch" + n;
    obj[branch] = n;
    for (let i = 9; i < 17; i++) obj[keys[i]] = i;
    checksum += obj.field0 + obj[branch] + obj.field16;
  }
  return checksum;
}
