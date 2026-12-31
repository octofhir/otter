// A mix of extracted calls, changing numeric inputs and calls on Math itself.
const cube = Math.cbrt;
function evaluate(x, y) {
    const z = Math.f16round(cube(x));
    return z + Math.hypot(x, y) + Math.log2(1 + y) + Math.clz32(x);
}
let sum = 0;
for (let i = 0; i < 2600; ++i) sum += evaluate(i % 11 - 5, i % 7);
if (!Number.isFinite(sum)) throw 1;
const huge = 2 ** 64;
if (Math.imul(huge, 3) !== 0 || Math.clz32(huge) !== 32) throw 2;
if (Math.abs(Math.hypot(3e200, 4e200) / 1e200 - 5) > 1e-12 || Math.hypot(1e-200, 0) !== 1e-200) throw 3;
if (Math.hypot(NaN, Infinity) !== Infinity || !Object.is(Math.sign(-0), -0)) throw 4;
if (!Object.is(Math.min(0, -0), -0) || !Object.is(Math.max(-0, 0), 0)) throw 5;
if (!Object.is(cube(-0), -0) || !Number.isNaN(cube(NaN))) throw 6;
let seen = "";
const arg = n => ({ valueOf() { seen += n; return n; } });
const value = Math.hypot(arg(3), arg(4), arg(12));
if (value !== 13 || seen !== "3412") throw 7;
if (Math.sign(arg(2), arg(9)) !== 1 || seen !== "34122") throw 8;
let caught = false;
try { cube(Symbol()); } catch (e) { caught = e instanceof TypeError; }
if (!caught) throw 9;
console.log(Math.round(sum), seen, caught);
