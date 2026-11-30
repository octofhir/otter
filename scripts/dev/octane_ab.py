#!/usr/bin/env python3
"""Paired Octane runs of one or more `otter` binaries, fresh process per sample.

usage: octane_ab.py [--runs N] [--suite NAME]... [--otter-args "ARG..."] [--out FILE]
                     [--pre-command "CMD..."] LABEL=/path/to/otter [...]

Each round runs every binary once as a new process, in the order given on even
rounds and in reverse order on odd rounds, so machine drift reaches all of them
alike. A suite is launched exactly as `benchmarks/run-octane.sh` launches it:
`otter run <prelude> base.js <suite files> <driver>`. The score is the line
`Score (version N): X` the suite prints. `--pre-command` prefixes the launch
(for example `taskpolicy -c performance`). With `--out`, every sample is
appended as one JSON line. Prints per-binary samples, median, min and max.
"""
import argparse
import json
import os
import pathlib
import re
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
OCTANE = pathlib.Path(os.environ.get("OCTANE", ROOT / "octane"))
SCORE = re.compile(r"^Score \(version \d+\): (\d+)")
SUITE_FILES = {
    "code-load": ["code-load.js"],
    "richards": ["richards.js"],
    "deltablue": ["deltablue.js"],
    "splay": ["splay.js"],
    "navier-stokes": ["navier-stokes.js"],
    "crypto": ["crypto.js"],
    "typescript": ["typescript.js", "typescript-input.js", "typescript-compiler.js"],
}
PRELUDE = """if (typeof print === "undefined") globalThis.print = function (s) { console.log(s); };
if (typeof read === "undefined") globalThis.read = function (name) { throw new Error("read(" + name + ") is not available"); };
"""


def compose(work):
    driver = work / "driver.js"
    driver.write_text("".join(
        line for line in (OCTANE / "run.js").read_text().splitlines(keepends=True)
        if not line.startswith("load(")))
    prelude = work / "prelude.js"
    prelude.write_text(PRELUDE)
    return prelude, driver


def run_one(pre_command, binary, otter_args, files):
    command = [*pre_command, binary, *otter_args, "run", *map(str, files)]
    started = time.perf_counter()
    done = subprocess.run(command, capture_output=True, text=True)
    wall_ms = (time.perf_counter() - started) * 1000
    output = done.stdout.splitlines()
    score = next((int(m.group(1)) for line in reversed(output)
                  if (m := SCORE.match(line))), None)
    return {
        "score": score,
        "wallMs": round(wall_ms, 1),
        "exitCode": done.returncode,
        "output": output[-2:] if score is None else [],
    }


def main():
    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--runs", type=int, default=10)
    parser.add_argument("--suite", action="append", required=True)
    parser.add_argument("--otter-args", default="")
    parser.add_argument("--pre-command", default="")
    parser.add_argument("--out")
    parser.add_argument("binaries", nargs="+", metavar="LABEL=/path/to/otter")
    options = parser.parse_args()

    labels = []
    for item in options.binaries:
        label, _, path = item.partition("=")
        if not path:
            sys.exit(f"expected LABEL=/path/to/otter, got {item!r}")
        if not os.access(path, os.X_OK):
            sys.exit(f"not executable: {path}")
        labels.append((label, path))
    otter_args = options.otter_args.split()
    pre_command = options.pre_command.split()
    out = open(options.out, "a") if options.out else None

    with tempfile.TemporaryDirectory() as directory:
        work = pathlib.Path(directory)
        prelude, driver = compose(work)
        for suite in options.suite:
            samples = {label: [] for label, _ in labels}
            for round_index in range(options.runs):
                order = labels if round_index % 2 == 0 else labels[::-1]
                for label, binary in order:
                    files = [prelude, OCTANE / "base.js",
                             *(OCTANE / f for f in SUITE_FILES[suite]), driver]
                    sample = run_one(pre_command, binary, otter_args, files)
                    sample.update(suite=suite, label=label, round=round_index,
                                  otterArgs=otter_args, preCommand=pre_command)
                    samples[label].append(sample)
                    if out:
                        out.write(json.dumps(sample) + "\n")
                        out.flush()
            for label, _ in labels:
                scores = [s["score"] for s in samples[label]]
                walls = [s["wallMs"] for s in samples[label]]
                if None in scores:
                    print(f"{suite:16s} {label:12s} FAILED "
                          f"{next(s['output'] for s in samples[label] if s['score'] is None)}")
                    continue
                print(f"{suite:16s} {label:12s} score median {statistics.median(scores):8.0f} "
                      f"min {min(scores):6d} max {max(scores):6d} | "
                      f"wall median {statistics.median(walls):7.0f} ms | {scores}")


if __name__ == "__main__":
    main()
