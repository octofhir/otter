#!/usr/bin/env python3
"""Seeded differential tests for compiled integer and indexed operations.

Each seed produces a standalone script with its own observable result. Run
the same source in fresh processes. Keep the exact source and diagnostics
for a mismatch, timeout, or unsuccessful execution. No generated files are
needed for passing seeds.
"""

import argparse
import json
import os
from pathlib import Path
import random
import subprocess
import sys
import time


def program(seed):
    rng = random.Random(seed)
    choose = rng.choice
    mask = choose([0, 1, 3, 7, 15, 31, 255, 65535, 2147483647, -1])
    shift = choose([-65, -32, -1, 0, 1, 2, 7, 16, 31, 32, 33, 63, 128])
    powers = 1 << rng.randrange(1, 32)
    scale = choose([powers, powers + 1, 1 - powers, 0, -1, 33, 65537])
    factors = [rng.randint(-2147483648, 2147483647) for _ in range(3)]
    acc_op = choose(["+", "-"])
    trunc = choose(["| 0", "^ 0", ">> 0", "<< 32", "& -1"])
    kind = choose(["Int8", "Uint8", "Uint8Clamped", "Int16", "Uint16",
                   "Int32", "Uint32", "Float32", "Float64"])
    alias = choose(["Int8", "Uint8", "Int16", "Uint16", "Int32", "Uint32"])
    slot = choose([0, 1, 2, 3, 7, 63, 64, 65, 255, 4095, 4096])
    length = choose([15, 16, 17, 31, 32, 33, 63, 64, 65, 129, 511, 1025])
    direction = choose([-1, 1])
    comparison = choose(["!=", "!==", "<" if direction == 1 else ">"])
    step = choose([0, 1, -7, 31, 65537, 2147483647, -2147483648])
    loops = rng.randint(512, 4096)
    initial = choose([0, -1, 2147483647, -2147483648])
    width = choose([3, 6, 11, 21, 29])
    bindings = []
    for i in range(width):
        expr = choose(["x", "y", "i", "factor", "x + y", "x - i"])
        bindings.append(f"const t{i} = ({expr}) ^ {rng.randint(-1000000, 1000000)};")
    order = list(range(width))
    rng.shuffle(order)
    left = " + ".join(f"t{i}" for i in order)
    right = " ^ ".join(f"t{i}" for i in reversed(order))
    size = choose([1, 2, 3, 4, 7, 8, 9, 15, 17, 63, 64, 65])
    index = rng.randrange(size)
    static = [str(rng.randint(-32768, 32767)) for _ in range(size)]
    if rng.randrange(2):
        static[index] = choose(["-0", "1.125", "-0.25"])
    dynamic = [choose(["i", "i - 1", "v", "", "i ^ 31"]) for _ in range(size)]
    dynamic[index] = "v"
    if dynamic[-1] == "":
        dynamic[-1] = "i"
    probe = rng.randrange(size)
    span = choose([1, 3, 8, 16, 65, 128])
    stride = choose([1, 2, 31, 1024])
    keys = [-stride * i for i in range(1, span + 1)]
    rng.shuffle(keys)
    keys.extend([-2147483648, 0, 1, -1, -1025])
    unit = choose(["charCodeAt", "codePointAt"])
    scan_start = choose([-7, -1, 0, 1, 8])
    units = [rng.randrange(65536) for _ in range(rng.randint(8, 64))]
    units.extend([0xD800, 0xDC00, 0xDC00, 0xD800])
    predicate = choose(["<", ">", "<=", ">=", "===", "!=="])
    number = choose(["0.5", "-0", "-1.25", "NaN", "-Infinity", "Infinity"])
    return f"""
"use strict";
function mix(x, y, factor, n) {{
  for (let i = 0; i < n; i++) {{
    x = (Math.imul(x, factor) + i) {trunc};
    y = (y {acc_op} Math.imul(i, x)) {trunc};
    {' '.join(bindings)}
    if ((x & {mask}) === 0) x ^= ({left});
    else y += ({right});
    x = Math.imul(x, {scale}) ^ (y >>> {shift});
    y = (y ^ (x << {shift})) | 0;
  }}
  return [x, y, x >>> 0, y >>> {shift}];
}}
function accumulate(i, limit, total, step) {{
  while (i {comparison} limit) {{
    total = total {acc_op} step;
    i += {direction};
  }}
  return [i, total, Object.is(total, -0)];
}}
function access(a, b, v) {{
  a[{slot}] = v;
  const before = a[{slot}];
  b[1] = v + 1;
  const after = a[{slot}];
  a[3] = v - 1;
  return (before | 0) ^ (after | 0) ^ (a[3] | 0) ^ (a[{slot}] | 0);
}}
function clearUp(a, n) {{
  let i = 0;
  while (i < n) {{ a[i] = 0; i++; }}
  return i;
}}
function clearDown(a, n) {{
  while (--n >= 0) a[n] = 0;
  return n;
}}
function words(word, n) {{
  for (let i = 0; i < n; ++i) {{
    word = (((word ^ i) >>> (i & 31)) | {mask}) >>> 0;
  }}
  return word;
}}
function literal(i, v) {{
  const a = [{",".join(static)}];
  const b = [{",".join(dynamic)}];
  a[{probe}] += i;
  b[{index}] = v;
  return [a, b];
}}
function arrays(n) {{
  let sum = 0;
  let saved;
  for (let i = 0; i < n; ++i) {{
    const pair = literal(i, i - 79);
    if (i === 4) saved = pair;
    sum = (sum + pair[0][{probe}] + pair[1][{index}]) | 0;
  }}
  const data = [sum, saved];
  for (const v of [-0, 1.25, 4294967295, NaN, null, true, "a"]) {{
    const [a, b] = literal(17, v);
    data.push(a, b, {probe} in b, Object.is(a[{index}], -0), Object.is(b[{index}], -0));
  }}
  return data;
}}
function signedKeys(a, keys, n) {{
  let h = 0;
  for (let i = 0; i < n; ++i) {{
    const k = keys[i % keys.length];
    h = (h + (a[k] | 0)) | 0;
    a[k] = i ^ h;
  }}
  return [h, a.length, keys.map(k => a[String(k)])];
}}
function scan(s, start) {{
  let h = 0;
  for (let i = start; i < s.length; i++) {{
    const c = s.{unit}(i);
    h = (Math.imul(h, 33) + (c | 0)) | 0;
  }}
  return h;
}}
function branch(a, b, n) {{
  let h = 0;
  for (let i = 0; i < n; i++) {{
    const x = a[i & 7];
    if (x {predicate} b) h ^= i;
    else h += i;
    if (x) h = Math.imul(h, 17);
  }}
  return h;
}}
const numbers = {json.dumps(factors)};
const results = [mix(...numbers, {loops}), mix(...numbers, 61)];
const keys = {json.dumps(keys)};
results.push(signedKeys([1, 2], keys, {loops}), signedKeys({{}}, keys, {loops}));
const text = String.fromCharCode(...{json.dumps(units)}).repeat(32);
results.push(scan(text, 0), scan(text.slice(1), {scan_start}), scan("abc", -1));
const floats = [1.25, -3.5, 0, -0, NaN, 9.75, -Infinity, Infinity];
results.push(branch(floats, 0.125, {loops}), branch(floats, {number}, {loops}));
results.push(words(4294967295, {loops * 3}), words(-1.25, 123), arrays({loops}));
for (const delta of [3, {step}, -0, 1.25]) {{
  results.push(accumulate(0, {loops * direction}, {initial}, delta));
}}
const memory = new ArrayBuffer(4104 * 8);
const a = new {kind}Array(memory);
const b = new {alias}Array(memory);
let hash = 0;
for (let i = 0; i < {loops}; i++) hash ^= access(a, b, i - 1027);
results.push(hash, access(a,b,2147483648), access(a,b,-13.5));
const region = a.subarray(1, {length + 1});
for (let k = 0; k < 96; k++) {{
  const n = {length} - (k % 5);
  a.fill(23, 0, {length + 2});
  hash += clearUp(region, n);
  hash ^= region[n - 1] + a[n + 1];
  region.fill(27);
  hash += clearDown(region, n);
  hash ^= region[n - 1] + a[n + 1];
}}
results.push(hash, a[0], a[{length + 1}], Array.from(region).join(","));
console.log(JSON.stringify(results));
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("otter", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--start", type=int, default=0)
    parser.add_argument("--count", type=int, default=20)
    parser.add_argument("--node", type=Path, help="additional local reference executable")
    parser.add_argument("--timeout", type=int, default=30)
    args = parser.parse_args()
    if args.count < 1 or args.timeout < 1:
        parser.error("count and timeout must be positive")
    exe = str(args.otter.resolve())
    modes = {"interpreter": [exe, "--interpreter"], "template": [exe, "--jitless"],
             "production": [exe]}
    if args.node:
        modes["node"] = [str(args.node.resolve())]
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("OTTER_", "NODE_", "DYLD_"))}
    args.output.mkdir(parents=True, exist_ok=False)
    start = time.monotonic()
    for offset in range(args.count):
        seed = args.start + offset
        source = program(seed)
        expected = None
        for name, command in modes.items():
            try:
                result = subprocess.run([*command, "-e", source], env=env,
                                        capture_output=True, timeout=args.timeout)
                status, out, err = result.returncode, result.stdout, result.stderr
            except subprocess.TimeoutExpired:
                status, out, err = "timeout", b"", b""
            if expected is None:
                expected = out
            if status != 0 or out != expected or not out.strip():
                path = args.output / f"seed-{seed}.js"
                path.write_text(source)
                path.with_suffix(".expected").write_bytes(expected)
                path.with_suffix(".actual").write_bytes(out)
                path.with_suffix(".stderr").write_bytes(err)
                print(f"FAIL {name} {status} seed={seed} source={path}", flush=True)
                return 1
        if offset == 0 or (offset + 1) % 100 == 0 or offset + 1 == args.count:
            print(f"passed {offset + 1}/{args.count} through seed={seed} "
                  f"in {time.monotonic() - start:.1f}s", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
