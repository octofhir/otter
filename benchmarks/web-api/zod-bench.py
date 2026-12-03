#!/usr/bin/env python3
"""Measure the flight API's Zod validation on already decoded requests."""

from contextlib import nullcontext
import argparse
import json
import os
import shutil
import signal
import statistics
import subprocess
from pathlib import Path

from run import ENV, HERE, JSC, JSC_FRAMEWORK, MANIFEST, capture, digest, fixtures, process_stats, rotate, sha

ROUNDS = 7
WARMUP = 1000
COUNT = 5000
TIMEOUT = 30


def prepare_script(work, esbuild, inputs, scenario, esm, *, warmup=WARMUP, count=COUNT):
    source = f"""
import {{ build }} from "./application.mjs";
const app = build([]);
const inputs = {json.dumps([json.loads(payload) for payload in inputs], separators=(",", ":"))};
function validate(count) {{
  let statusSum = 0;
  for (let i = 0; i < count; i++) statusSum += app.batch(inputs[i % inputs.length]).status;
  return statusSum;
}}
const warm = validate({warmup});
const start = performance.now();
const measured = validate({count});
const workMs = performance.now() - start;
const outputs = inputs.map(input => app.batch(input));
const write = typeof print === "function" ? print : line => console.log(line);
write(JSON.stringify({{ warm, measured, workMs, outputs }}));
"""
    path = work / ("zod-" + scenario + (".mjs" if esm else ".cjs"))
    if esm:
        path.write_text(source)
        return path
    subprocess.run([esbuild, "--bundle", "--platform=browser", "--format=iife",
                    "--target=es2022", "--sourcefile=zod-bench.mjs",
                    f"--outfile={path}", "--log-level=error"],
                   cwd=work, input=source, text=True, env=ENV, check=True)
    return path


def trial(command, oracle, status, *, warmup=WARMUP, count=COUNT):
    with subprocess.Popen(["/usr/bin/time", "-l", *command], env=ENV, text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          start_new_session=True) as process:
        try:
            stdout, stderr = process.communicate(timeout=TIMEOUT)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.communicate()
            raise
    if process.returncode:
        raise RuntimeError(stderr[:800])
    payload = json.loads(stdout)
    observed = [digest(output["status"], output["body"]) for output in payload["outputs"]]
    if observed != oracle or payload["warm"] != warmup * status or payload["measured"] != count * status:
        raise RuntimeError("wrong status or response")
    stats = process_stats(stderr)
    serviced = warmup + count + len(oracle)
    values = {"warmUs": payload["workMs"] * 1000 / count}
    if "processUserCpuMs" in stats:
        values["cpuUs"] = (stats["processUserCpuMs"] + stats["processSysCpuMs"]) * 1000 / serviced
    if "instructions" in stats:
        values["instructions"] = stats["instructions"] / serviced
    for key, label in (("footprintBytes", "physicalMiB"), ("rssBytes", "rssMiB")):
        if key in stats:
            values[label] = stats[key] / 2**20
    return values


def main(args, raw):
    counts = dict(warmup=args.warmup, count=args.count)
    failures = 0
    work = args.work.resolve()
    if sha(args.input) != MANIFEST["input"]["sha256"]:
        raise SystemExit("Public input checksum differs")
    if sha(HERE / "package-lock.json") != sha(work / "package-lock.json"):
        raise SystemExit("Installed dependency manifest differs")
    shutil.copyfile(HERE / "application.mjs", work / "application.mjs")
    esbuild = work / "node_modules" / ".bin" / "esbuild"
    requests, portable = fixtures(json.loads(args.input.read_bytes()))
    cases = {"batch": 200, "invalid": 422}
    scripts = {name: prepare_script(work, esbuild, portable[name], name, args.esm, **counts) for name in cases}
    node = capture(shutil.which("fnm"), "exec", "--using=26.14.0", "node", "-p", "process.execPath")
    bun = shutil.which("bun")

    def otter(binary):
        return [str(binary.resolve()), "--timeout", "0", "run"]

    engines = {"otter": otter(args.otter), "node": [node], "bun": [bun]}
    if not args.esm:
        engines["jsc"] = [str(JSC)]
    if args.before is not None:
        engines["before"] = otter(args.before)
    versions = [f"Node {capture(node, '--version')}", f"Bun {capture(bun, '--version')}"]
    if not args.esm:
        jsc_version = capture("/usr/libexec/PlistBuddy", "-c", "Print CFBundleVersion",
                              str(JSC_FRAMEWORK / "Resources/Info.plist"))
        versions.append(f"JSC {jsc_version}")
    mode = "native ESM" if args.esm else "portable bundle"
    print(f"Zod 3.25.76, {mode}, {args.warmup} warmup and {args.count} measured per round, {args.rounds} rounds")
    print(", ".join(versions), flush=True)
    for scenario, status in cases.items():
        oracle = [request.expected for request in requests[scenario]]
        results = {engine: [] for engine in engines}
        for round_index in range(args.rounds):
            for engine in rotate(tuple(engines), round_index, round_index >= 5):
                cmd = [*engines[engine], str(scripts[scenario])]
                record = dict(case=scenario, engine=engine, round=round_index + 1, command=cmd)
                try:
                    stats = trial(cmd, oracle, status, **counts)
                except (RuntimeError, ValueError, OSError, subprocess.TimeoutExpired) as error:
                    failures += 1
                    record.update(status="timeout" if isinstance(error, subprocess.TimeoutExpired) else "error",
                                  diagnostic=str(error))
                    print(f"{scenario} {engine} round {round_index + 1} failed: {error}", flush=True)
                else:
                    results[engine].append(stats)
                    record.update(status="ok", **stats)
                if raw:
                    print(json.dumps(record), file=raw, flush=True)
        print(scenario, flush=True)
        for engine, rows in results.items():
            print(engine, f"{len(rows)}/{args.rounds}")
            for name in dict.fromkeys(name for row in rows for name in row):
                values = [row[name] for row in rows if name in row]
                print(f"  {name} {statistics.median(values):.2f} [{min(values):.2f}, {max(values):.2f}]")

    return int(failures != 0)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--otter", type=Path, required=True)
    parser.add_argument("--before", type=Path)
    parser.add_argument("--input", type=Path, required=True)
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--esm", action="store_true", help="load the installed ESM package via the runtime's loader")
    parser.add_argument("--rounds", type=int, default=ROUNDS)
    parser.add_argument("--warmup", type=int, default=WARMUP)
    parser.add_argument("--count", type=int, default=COUNT)
    parser.add_argument("--raw", type=Path, help="write one JSONL record per trial, including failures")
    args = parser.parse_args()
    if args.rounds < 1 or args.count < 1 or args.warmup < 0:
        parser.error("rounds and count must be positive and warmup nonnegative")
    with args.raw.open("w") if args.raw else nullcontext() as raw:
        raise SystemExit(main(args, raw))
