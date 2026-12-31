// Exercise fields inside an object, fields in an overflow slab, and a
// numeric array that widens to tagged storage while the references are live.
function check(ok) {
  if (!ok) throw new Error("tagged slot value changed during collection");
}

const shared = { id: 31 };
function MakeRecord() {
  this.first = shared;
  for (let i = 0; i < 20; ++i) this["field" + i] = 0;
  this.last = shared;
  this.keep = null;
  this.items = [1.5, 2.5, 3.5, 4.5];
}
function update(record, value) {
  record.first = value;
  record.last = value;
  record.items[0] = value;
}
const records = Array.from({ length: 768 }, () => new MakeRecord());
if (typeof gc === "function") gc();
let sum = 0;
for (let lane = 0; lane < 28; ++lane) {
  const ref = { id: lane };
  for (let i = 0; i < records.length; ++i) {
    const record = records[i];
    let value = i & 1 ? ref : -442;
    update(record, value);
    check(record.first === value && record.last === value && record.items[0] === value);
    sum += i & 1 ? record.items[0].id : record.first;
  }
  // Let only the object and its backing storage retain this reference.
  records[lane].keep = { id: lane + 100 };
  for (let n = 0; n < 512; ++n) ({ n, next: [lane, n, "allocation"] });
}
for (let i = 0; i < 28; ++i) sum += records[i].keep.id;
check(sum === -4604054);
console.log("ok:concurrent-tagged-slots", sum);
