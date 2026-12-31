"use strict";

function run(first, next, replaceAt, n, effect) {
  let view = first;
  let total = 0;
  for (let i = 0; i < n; ++i) {
    if (i === replaceAt) {
      view = next;
      effect(view);
    }
    const index = i & 3;
    const old = view[index];
    view[index] = 700 + (i & 15);
    total += old === undefined ? 511 : old;
  }
  return total;
}

function expected(first, next, replaceAt, n, nextMask, detach) {
  let length = 4;
  let view = first;
  let total = 0;
  for (let i = 0; i < n; ++i) {
    if (i === replaceAt) {
      view = next;
      if (detach) length = 0;
    }
    const index = i & 3;
    if (index < length) {
      total += view[index];
      const mask = view === first ? 255 : nextMask;
      view[index] = (700 + (i & 15)) & mask;
    } else {
      total += 511;
    }
  }
  return total;
}

let effects = 0;
let collect = false;
let detach = false;
function effect(view) {
  effects++;
  if (collect && typeof gc === "function") gc();
  if (detach) view.buffer.transfer();
}

const first = new Uint8Array(4);
const next = new Uint8Array(4);
let checksum = 0;
for (let i = 0; i < 450; ++i) checksum += run(first, next, 15, 96, effect);
if (effects !== 450 || checksum <= 0) throw Error("warmup effects");

function check(replacement, initial, mask, detaches, label) {
  first.fill(23);
  effects = 0;
  detach = detaches;
  const actual = run(first, replacement, 19, 97, effect);
  const reference = expected([23, 23, 23, 23], initial, 19, 97, mask, detaches);
  if (actual !== reference || effects !== 1) throw Error(label + ": " + actual + " != " + reference);
}

collect = true;
check(new Uint8Array([1, 2, 3, 4]), [1, 2, 3, 4], 255, false, "moving collection");
check(new Uint16Array([345, 346, 347, 348]), [345, 346, 347, 348], 65535, false, "changed element kind");
const rab = new ArrayBuffer(5, {maxByteLength: 16});
const tracking = new Uint8Array(rab);
tracking.set([21, 22, 23, 24]);
check(tracking, [21, 22, 23, 24, 0], 255, false, "tracking view");
check(new Uint8Array([1, 2, 3, 4]), [1, 2, 3, 4], 255, true, "detached replacement");
console.log("typed-array-loop-view-ok");
