#!/usr/bin/env python3
"""Time one prepared warm program against Bun on Darwin, verifying every result."""
import argparse
import json
import shutil
from pathlib import Path

from run import PROTOCOL, SUITE, execute


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("script", type=Path, help="Prepared cold, warm or throughput script")
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--bun", default=shutil.which("bun") or "bun")
    parser.add_argument("--jsc", type=Path, help="Also time the standalone JavaScriptCore shell")
    parser.add_argument("--node", type=Path, help="Also time this Node executable")
    parser.add_argument("--reverse", action="store_true", help="Reverse each round's engine order")
    parser.add_argument("--rounds", type=int, default=PROTOCOL["rounds"])
    parser.add_argument("--expect", action="append", required=True,
                        help="Expected fingerprint, repeat in order for rotating inputs")
    parser.add_argument("--iterations", type=int, help="Expected measured count for a custom throughput run")
    args = parser.parse_args()
    case = next((item for item in SUITE["main"] + SUITE["focused"]
                 if args.script.name in {f"{item['id']}.{mode}.cjs" for mode in ("cold", "warm", "throughput")}), None)
    if case is None:
        parser.error("expected a prepared cold, warm or throughput script from the main suite")
    if args.rounds < 1:
        parser.error("rounds must be positive")
    throughput = args.script.name.endswith(".throughput.cjs")
    if throughput and ("throughputCount" not in case or len(args.expect) != 1):
        parser.error("throughput mode requires a fixed-input case and one expected fingerprint")
    if args.iterations is not None:
        if not throughput or args.iterations < 1:
            parser.error("--iterations requires a throughput script and a positive count")
        case = dict(case, throughputCount=args.iterations)
    cold = args.script.name.endswith(".cold.cjs")
    count = 1 if cold else case["throughputCount"] if throughput else case["count"]
    expected = (args.expect if throughput or cold else
                [args.expect[i % len(args.expect)] for i in range(case["warmup"] + count)])
    engines = {"before": str(args.before.resolve()), "after": str(args.after.resolve()), "bun": args.bun}
    if args.jsc:
        engines["jsc"] = str(args.jsc.resolve())
    if args.node:
        engines["node"] = str(args.node.resolve())
    names = list(engines)
    for index in range(args.rounds):
        offset = index % len(names)
        order = names[offset:] + names[:offset]
        if args.reverse != (index >= len(names)):
            order.reverse()
        for engine in order:
            command = [engines[engine]]
            if engine in {"before", "after"}:
                command.extend(["--timeout", "0", "run"])
            command.append(str(args.script.resolve()))
            result = execute(command, PROTOCOL["warmTimeoutSeconds"], timed=True)
            data = result["payload"] or {}
            if (result["exit"] or result["timeout"] or data.get("hashes") != expected
                    or data.get("count") != count):
                raise SystemExit(f"{engine}: invalid result or failed execution: {result}")
            print(json.dumps(dict(
                round=index + 1, engine=engine, command=command,
                ms=data["workMs"] / count, validationMs=data["validationMs"] / count,
                readyMs=result["readyMs"], wallSeconds=result["darwinRealMs"] / 1000,
                cpuSeconds=(result["userMs"] + result["sysMs"]) / 1000,
                instructions=result["instructions"], rss=result["rssBytes"],
                expected=args.expect, hashesChecked=len(expected),
            )), flush=True)


if __name__ == "__main__":
    main()
