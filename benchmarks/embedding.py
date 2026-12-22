"""Measure direct embedding latency and process peak RSS on macOS or Linux."""

import argparse
import itertools
import json
import os
from pathlib import Path
import random
import statistics
import subprocess
import sys
import tempfile


def build():
    command = [
        "cargo", "build", "--locked", "--release", "-p", "otter-runtime",
        "--bench", "embedding", "--message-format=json-render-diagnostics",
    ]
    output = subprocess.check_output(command, text=True)
    for line in output.splitlines():
        event = json.loads(line)
        if event.get("executable") and event["target"]["name"] == "embedding":
            return Path(event["executable"])
    raise RuntimeError("Cargo did not report the embedding benchmark executable")


def measure(binary, mode, rows, workers, count):
    command = [str(binary.resolve()), mode, str(rows), str(workers)]
    if count is not None:
        command.append(str(count))
    # Each child has its own high-water mark, including preparation and warmup.
    with tempfile.TemporaryFile() as output:
        with subprocess.Popen(command, stdout=output) as child:
            _, status, usage = os.wait4(child.pid, 0)
            child.returncode = os.waitstatus_to_exitcode(status)
            if child.returncode:
                raise subprocess.CalledProcessError(child.returncode, command)
        output.seek(0)
        sample = json.load(output)
    sample["peak_rss_bytes"] = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
    return sample


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs="*", type=Path)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--runs", type=int, default=100, help="requests per worker")
    parser.add_argument("--rows", type=int, nargs="+")
    parser.add_argument("--threads", type=int, nargs="+", default=[1, 4])
    cohort = parser.add_mutually_exclusive_group()
    cohort.add_argument("--direct", action="store_true",
                        help="compare template run_script with call_global on the same handler")
    cohort.add_argument("--resident", type=int, metavar="ISOLATES",
                        help="retain this many live isolates with numeric tables")
    cohort.add_argument("--properties", type=int, metavar="ISOLATES",
                        help="retain this many live isolates with named properties")
    cohort.add_argument("--constants", type=int, metavar="ISOLATES",
                        help="retain live isolates with static Unicode property names")
    cohort.add_argument("--patterns", type=int, metavar="ISOLATES",
                        help="restore compiled regular expressions and execute one per isolate")
    cohort.add_argument("--library", type=int, metavar="ISOLATES",
                        help="initialize library functions and invoke one cold handler per isolate")
    parser.add_argument("--strides", nargs="+", type=int, default=[0, 16384, 1],
                        help="resident mode write strides (0 reads only, 1 overwrites all)")
    args = parser.parse_args()
    if sys.platform not in ("darwin", "linux"):
        parser.error("peak RSS measurements require macOS or Linux")
    if args.rows is None:
        args.rows = [0, 1024, 4096]
        if args.resident is not None:
            args.rows = [1_048_576]
        elif args.library is not None or args.patterns is not None:
            args.rows = [1, 64, 256]
        elif args.properties is not None or args.constants is not None:
            args.rows = [1, 1024, 4096]
    if args.rounds < 1:
        parser.error("expected at least one round")
    if args.resident is not None:
        if args.resident < 1 or min(args.strides) < 0 or not all(
            1 <= n <= 8_000_000 for n in args.rows
        ):
            parser.error("expected positive isolate count, nonnegative strides and 1..8000000 rows")
        params = (["resident"], args.rows, [args.resident], args.strides)
    elif args.library is not None or args.patterns is not None:
        mode = "patterns" if args.patterns is not None else "library"
        isolates = getattr(args, mode)
        if isolates < 1 or not all(1 <= n <= 100_000 for n in args.rows):
            parser.error("expected positive isolate count and 1..100000 entries")
        params = ([mode], args.rows, [isolates], [None])
    elif args.properties is not None or args.constants is not None:
        mode = "constants" if args.constants is not None else "properties"
        isolates = getattr(args, mode)
        if isolates < 1 or not all(1 <= n <= 100_000 for n in args.rows):
            parser.error("expected positive isolate count and 1..100000 properties")
        params = ([mode], args.rows, [isolates], [None])
    else:
        if min(args.runs, *args.threads) < 1 or not all(0 <= n <= 100_000 for n in args.rows):
            parser.error("expected positive counts and 0..100000 rows")
        modes = ["template", "direct"] if args.direct else ["fresh", "template"]
        params = (modes, args.rows, args.threads, [args.runs])

    binaries = args.binaries or [build()]
    cases = list(itertools.product(binaries, *params))
    samples = {case: [] for case in cases}
    rng = random.Random(42)
    for _ in range(args.rounds):
        rng.shuffle(cases)
        for case in cases:
            samples[case].append(measure(*case))

    results = []
    for (binary, mode, rows, workers, count), runs in samples.items():
        config = dict(isolates=workers) if mode in ("properties", "constants", "library", "patterns", "resident") else dict(threads=workers)
        if mode == "resident":
            config["stride"] = count
        medians = {
            key: statistics.median(run[key] for run in runs)
            for key in runs[0] if key not in ("mode", "rows") and key not in config
        }
        results.append(dict(binary=str(binary), mode=mode, rows=rows, **config,
                            medians=medians, samples=runs))
    print(json.dumps(results, indent=2))


if __name__ == "__main__":
    main()
