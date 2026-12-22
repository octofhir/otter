"""Compare empty direct hosts on Linux and macOS. Run at the workspace root."""

import argparse
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time


def peak_rss(binary):
    with subprocess.Popen([binary]) as child:
        _, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
        if child.returncode:
            raise subprocess.CalledProcessError(child.returncode, binary)
    return usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)


def measure(host, args, target):
    package = f"otter-{host}"
    example = f"empty_{host}"
    common = ["--locked", "-p", package]
    tree = subprocess.check_output([
        "cargo", "tree", *common, "--edges", "normal,build", "--prefix", "none",
        "--format", "{p}",
    ], text=True)
    # Repeated dependencies get a (*) suffix in cargo tree.
    packages = {line.removesuffix(" (*)") for line in tree.splitlines() if line}
    command = [
        "cargo", "build", *common, "--example", example, "--profile", args.profile,
        "--message-format=json-render-diagnostics",
    ]
    if args.cold:
        command.extend(["--target-dir", target])
    start = time.monotonic()
    output = subprocess.check_output(command, text=True)
    seconds = time.monotonic() - start
    binary = next(
        Path(event["executable"]) for event in map(json.loads, output.splitlines())
        if event.get("executable") and event["target"]["name"] == example
    )
    return {
        "host": package, "profile": args.profile, "cold_target": args.cold,
        "build_seconds": round(seconds, 3), "dependency_packages": len(packages) - 1,
        "binary_bytes": binary.stat().st_size, "rounds": args.rounds,
        "median_peak_rss_bytes": statistics.median(peak_rss(binary) for _ in range(args.rounds)),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", default="release")
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--cold", action="store_true",
                        help="build each host in its own temporary empty target")
    args = parser.parse_args()
    if sys.platform not in ("linux", "darwin") or args.rounds < 1:
        parser.error("requires Linux or macOS and a positive number of rounds")
    for host in ("runtime", "web"):
        with tempfile.TemporaryDirectory(prefix="otter-footprint-") as target:
            print(json.dumps(measure(host, args, target)), flush=True)


if __name__ == "__main__":
    main()
