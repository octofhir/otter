function classify(value) {
  switch (value) {
    case '': return 1;
    case 'RD': return 2;
    case '/CharStrings': return 3;
    case '/LanguageGroup': return 4;
    case 'abcdefghijklmnop': return 5;
    case 'ab\0xé': return 6;
    case '\u2603': return 7;
    default: return 0;
  }
}

function differs(value) {
  return value !== '/CharStrings';
}

function classifyGroup(value, base) {
  let result = base;
  switch (value) {
    case 'abc': result += 1; break;
    case 'zzzz': result += 2; break;
    case 'abcde': result += 3; break;
    case 'def': result += 4; break;
    case 'abcd': result += 5; break;
    case 'abc': throw Error('duplicate matched out of source order');
    case '': result += 6; break;
    default: result += 90; break;
  }
  return result;
}

const samples = [
  '', 'RD', '/CharStrings', '/LanguageGroup', 'abcdefghijklmnop', 'ab\0xé', '\u2603',
  '/charStrings', '/CharStrings!', 'ab\0xÉ', new String('RD'), null, undefined,
  { valueOf() { throw Error('strict comparison coerced an object'); } },
  'zz/CharStringsqq'.slice(2, -2),
  ('/' + String.fromCharCode(67)) + ('har' + 'Strings'),
  ('_' + '\u2603' + '_').slice(1, 2),
  String.fromCharCode(0x61, 0x62, 0, 0x78, 0xe9),
  'abcdefghijklmnoq',
  'abc', 'zzzz', 'abcde', 'def', 'abcd', 'bcde', 'abcdef',
];
let checksum = 0;
for (let i = 0; i < 1600; i++) {
  const value = samples[i % samples.length];
  checksum = ((checksum * 31) + classify(value) * 2 + +differs(value)) | 0;
  checksum = (checksum + classifyGroup(value, i)) | 0;
}
console.log(checksum, samples.map(classify).join(','));
