const numbers = [-1, 0, -0, 1, 5.535220560000001, 1e21, 1e-7, NaN, Infinity, -Infinity];
const numericText = "-1|0|0|1|5.535220560000001|1e+21|1e-7|NaN|Infinity|-Infinity";
if (numbers.join("|") !== numericText) throw Error("decimal text");
if ([1, 2, 3, 4].join("") !== "1234") throw Error("empty separator");
if ([1.5, 4.5, -0.5].join("-") !== "1.5-4.5--0.5") throw Error("double storage");

const prefix = "éABCDEFG".repeat(150);
const latinSlice = prefix.slice(4, 1100);
const rope = prefix + "\ud800" + "中".repeat(700);
const wideSeparator = rope.slice(1195, 1206);
const expected = ["", "0", "5.535220560000001", latinSlice, "", rope, "true"];
const values = [null, -0, 5.535220560000001, latinSlice, undefined, rope, true];
let checksum = 0;
for (let i = 0; i < 70; i++) {
  for (const sep of ["|", wideSeparator, "", rope]) {
    const text = values.join(sep);
    const reference = expected[0] + sep + expected[1] + sep + expected[2] + sep +
      expected[3] + sep + expected[4] + sep + expected[5] + sep + expected[6];
    if (text !== reference) throw Error("width or separator");
    checksum += text.length;
  }
  const distinct = [];
  for (let n = 1; n <= 130; n++) distinct.push(n / 17 - 70);
  distinct.push(...numbers);
  if (!distinct.join("|").endsWith(numericText)) throw Error("decimal cache collisions");
}

const changing = [3, 4, 5, 6];
const effects = [];
const separator = { toString() {
  effects.push("separator");
  changing[1] = { toString() {
    effects.push("element");
    changing.length = 2;
    if (typeof gc === "function") gc();
    return "\udfff";
  }};
  return wideSeparator;
}};
const actual = changing.join(separator);
if (actual !== "3" + wideSeparator + "\udfff" + wideSeparator + wideSeparator ||
    effects.toString() !== "separator,element") throw Error("live reads after coercion");

const inherited = [1, , 3];
const proto = Object.create(Array.prototype, {
  1: { get() { effects.push("getter"); inherited[2] = 7; return 12345678901234567890n; } }
});
Object.setPrototypeOf(inherited, proto);
if (inherited.join("") !== "1123456789012345678907" || effects.at(-1) !== "getter")
  throw Error("inherited hole");

let abrupt = false;
try { ["text", Symbol("stop"), 5].join("|"); }
catch (error) { abrupt = error instanceof TypeError; }
if (!abrupt) throw Error("join conversion exception");
console.log("primitive join:" + checksum + ":" + effects.join(","));
