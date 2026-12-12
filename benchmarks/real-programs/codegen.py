#!/usr/bin/env python3
"""Compare fixed batches of numeric and array kernels on Darwin.

Each row describes a fresh process. The checksum oracle is an untimed
Node run. The clock encloses only repeated JS work after two warmups.
Instruction counts and memory include startup and validation.
"""
import argparse
import json
from pathlib import Path
from tempfile import TemporaryDirectory

from run import execute

ROOT = Path(__file__).resolve().parents[1]
FOCUSED = {
    "clear-reverse": 120, "clear-forward": 120, "constant-slots": 32,
    "fused-hash": 36, "view-slots": 128, "branch-values": 128,
    "numeric-literals": 36, "mixed-literals": 36, "signed-keys": 8,
    "string-bounds": 32,
}
EXISTING = {
    "branch-phi": 160, "bitwise-mix": 96, "dense-array": 128,
    "countdown-phi": 256, "integer-scalar": 36, "numeric-leaf": 512,
    "typed-parameter-loop": 640, "math-intrinsics": 320,
    "method-call-monomorphic": 64, "property-polymorphic": 16,
    "boxed-double-property": 128, "string-concat": 16,
}


def prepare(directory, case):
    folder = ROOT / ("fixtures/codegen" if case in FOCUSED else "scripts")
    count = (FOCUSED | EXISTING)[case]
    script = directory / f"{case}.cjs"
    script.write_text((folder / f"{case}.js").read_text() + f"""
const expected = engineKernel();
let result = engineKernel();
if (result !== expected) throw new Error("inconsistent warmup");
const start = performance.now();
for (let pass = 0; pass < {count}; pass++) {{
  result = engineKernel();
  if (result !== expected) throw new Error("inconsistent result");
}}
const workMs = performance.now() - start;
console.log("BENCH " + JSON.stringify({{workMs, count:{count}, hashes:[expected, result]}}));
""")
    return script


def trial(command, case, script, expected=None):
    row = execute([*command, str(script)], 120, timed=expected is not None)
    data = row["payload"]
    if (row["exit"] or row["timeout"] or not data
            or data.get("count") != (FOCUSED | EXISTING)[case]
            or len(data.get("hashes", [])) != 2
            or None in data["hashes"]
            or (expected is not None and data["hashes"] != expected)):
        raise RuntimeError((command, case, expected, row))
    if expected is None:
        return data["hashes"]
    return dict(ms=data["workMs"] / data["count"], instr=row["instructions"],
                rss=row["rssBytes"], memory=row["footprintBytes"], wall=row["wallMs"],
                cycles=row["cycles"], hashes=data["hashes"], status="ok")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--node", default="node")
    parser.add_argument("--rounds", type=int, default=10)
    parser.add_argument("--case", choices=list(FOCUSED | EXISTING), action="append")
    args = parser.parse_args()
    if args.rounds <= 0:
        parser.error("rounds must be positive")
    engines = {"base": [str(args.before.resolve()), "--timeout", "0", "run"],
               "after": [str(args.after.resolve()), "--timeout", "0", "run"]}
    with TemporaryDirectory() as directory:
        cases = args.case or list(FOCUSED | EXISTING)
        scripts = {c: prepare(Path(directory), c) for c in cases}
        expected = {c: trial([args.node], c, scripts[c]) for c in cases}
        for i in range(args.rounds):
            for case in cases:
                for name in reversed(engines) if i % 2 else engines:
                    metrics = trial(engines[name], case, scripts[case], expected[case])
                    print(json.dumps(dict(metrics, name=name, case=case, round=i)), flush=True)


if __name__ == "__main__":
    main()
