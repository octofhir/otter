// Counted element loops may check parallel index ranges before their first
// iteration. A failed proof must preserve ordinary reads, writes and coercion.
function accumulate(source, target, start, end, offset) {
    for (let index = start, position = offset; index <= end; ++index, ++position) {
        target[position] = source[index] + target[position];
    }
}

function stencil(data, copy, start, limit, position) {
    for (let index = start, cursor = position; index < limit; ++index, ++cursor) {
        copy[cursor] = data[cursor - 1] + data[cursor] + data[cursor + 1];
    }
}

function finalIncrement(source, target, start, end, offset) {
    for (let i = start, j = offset; i <= end; ++i, ++j) {
        target[j] = target[j] + source[i];
    }
}

const source = Array.from({ length: 64 }, (_, index) => index + 0.25);
const output = Array.from({ length: 64 }, () => 0.5);
const doubles = Float64Array.from(source);
const copy = new Float64Array(64);
const last = new Float64Array(64);
for (let run = 0; run < 160; ++run) {
    accumulate(source, output, 0, 63, 0);
    stencil(doubles, copy, 0, 62, 1);
    finalIncrement(doubles, last, 0, 63, 0);
}
console.log(output[0], output[63], copy[0], copy[61], copy[62]);

let inherited = 0;
Object.defineProperty(Array.prototype, 64, {
    configurable: true,
    get() {
        ++inherited;
        return 0.75;
    },
    set(value) {
        if (value !== 0.75) throw new Error("unexpected inherited write");
    },
});
try {
    accumulate(source, output, 63, 64, 0);
    accumulate(source, output, 2, 1, -1);
    console.log(output[0], output[1], inherited);
} finally {
    delete Array.prototype[64];
}

const previous = copy[61];
stencil(doubles, copy, 0, 2, 63);
console.log(copy[61] === previous, Number.isNaN(copy[63]), copy[64]);

// The backedge of this single inclusive iteration overflows Int32 even
// though the destination index is valid. The interpreter advances to Double.
finalIncrement(doubles, last, 0x7fffffff, 0x7fffffff, 1);
console.log(Number.isNaN(last[1]));
