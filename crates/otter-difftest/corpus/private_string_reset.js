// Reset and read-only branches can preserve a private accumulator; published
// token versions must stay immutable when later iterations extend them.
function classify(source) {
  let token = "";
  let sum = 0;
  for (let i = 0; i < source.length; i++) {
    const unit = source.charCodeAt(i);
    const character = String.fromCharCode(unit);
    if (unit === 32) {
      sum = (sum + ((parseInt(token, 10) || token.length) | 0)) | 0;
      token = "";
    } else {
      token += character;
      if (token === "abc") sum += 11;
      if (token.length === 13) sum += 23;
    }
  }
  return sum ^ token.length;
}

function retain(source, returned, words) {
  let token = "";
  let sum = 0;
  for (let i = 0; i < source.length; i++) {
    const unit = source.charCodeAt(i);
    const character = String.fromCharCode(unit);
    if (unit === 32) {
      token = "";
    } else {
      token += character;
      if (unit === 33) {
        returned.push(token);
        words.set(token, token.length);
      } else if (token === "abc") {
        sum += token.length;
      }
    }
  }
  return sum ^ token.length;
}

function readPrevious(source) {
  let token = "";
  let hits = 0;
  for (let i = 0; i < source.length; i++) {
    const unit = source.charCodeAt(i);
    if (unit === 32) {
      token = "";
    } else {
      const previous = token;
      token += String.fromCharCode(unit);
      if (previous === "abc") hits++;
    }
  }
  return hits;
}

const input = "abc 12345 abcdefghijklmnop ABC ab!cdefghij!klm 7 ";
let expected = 0;
for (let j = 0; j < 240; j++) {
  expected = (expected + classify(input)) | 0;
  if (readPrevious(input) !== 1) throw Error("previous token changed");
}
const texts = [];
const dictionary = new Map();
let retained = 0;
for (let j = 0; j < 160; j++) retained += retain(input, texts, dictionary);
if (typeof gc === "function") gc();
for (let j = 0; j < texts.length; j += 2) {
  if (texts[j] !== "ab!" || texts[j + 1] !== "ab!cdefghij!")
    throw Error("published token changed: " + texts[j] + " " + texts[j + 1]);
}
if (dictionary.get("ab!") !== 3 || dictionary.get("ab!cdefghij!") !== 12)
  throw Error("invalid token key");
console.log("resettable strings:" + expected + ":" + retained + ":" + texts.length);
