// Keep both branches alive across tail growth, compaction and slicing.
let latin = "0123456789abcdefghijklmnopqrstuvwxyz";
for (let i = 0; i < 250; i++) latin += i % 2 ? "xy" : "z";
const fork = latin + "!";
const other = latin + "?";
let wide = "Ж";
for (let i = 0; i < 150; i++) wide = "π" + wide + "😀";
const joined = fork + wide + other;
const middle = joined.slice(fork.length, joined.length - other.length);
if (fork !== latin + "!" || other !== latin + "?" ||
    middle !== "π".repeat(150) + "Ж" + "😀".repeat(150) ||
    joined.slice(0, latin.length) !== latin || !joined.endsWith(other)) {
    throw new Error("rope content changed");
}
console.log(joined.length, joined.indexOf("Ж"), middle.charCodeAt(151), latin.slice(-9));
