#!/usr/bin/env python3
"""Run pinned Octane and Web Tooling in fresh, sequential global script realms.

Fetch the sources from local Git objects. All engines receive the same single
entry point. Web Tooling runs directly. Octane needs a shell load function.
A partial run is a diagnostic only, never a suite score.
"""
import argparse
import json
import math
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from run import ENV, HERE, JSC, execute, global_script, sha

CACHE = HERE.parent / ".suite-cache"
OCTANE = "570ad1ccfe86e3eecba0636c8f932ac08edec517"
WEB = "04382468e2438c0849883a89d632a7d350672ee4"
FILES = """base richards deltablue crypto raytrace earley-boyer regexp splay
navier-stokes pdfjs mandreel gbemu-part1 gbemu-part2 code-load box2d zlib
zlib-data typescript typescript-input typescript-compiler""".split()
OCTANE_NAMES = """Richards DeltaBlue Crypto RayTrace EarleyBoyer RegExp Splay
SplayLatency NavierStokes PdfJS Mandreel MandreelLatency Gameboy CodeLoad
Box2D zlib Typescript""".split()
WEB_NAMES = """acorn babel babel-minify babylon buble chai coffeescript espree
esprima jshint lebab postcss prepack prettier source-map terser typescript
uglify-js""".split()


def source(repo, commit, filename):
    return subprocess.check_output(
        ["git", "-C", CACHE / repo, "show", f"{commit}:{filename}"], env=ENV)


def prepare(work, suite):
    if suite == "web":
        cli = work / "cli.js"
        cli.write_bytes(source("web-tooling-benchmark", WEB, "cli.js"))
        return cli
    # Octane's unmodified run.js selects the files and their order.
    files = {name + ".js": source("octane", OCTANE, name + ".js").decode()
             for name in ["run", *FILES]}
    return global_script(work / "octane.cjs", files, "run.js")


def scores(suite, output):
    expected, total = ((OCTANE_NAMES, "Score (version 9)") if suite == "octane"
                       else (WEB_NAMES, "Geometric mean"))
    result = {}
    for line in output.splitlines():
        if "Encountered error" in line:
            raise ValueError(line)
        name, sep, token = line.strip().partition(":")
        if sep and name in [*expected, total]:
            if suite == "web" and not token.endswith(" runs/s"):
                raise ValueError(line)
            value = float(token.removesuffix(" runs/s"))
            if name in result or not math.isfinite(value) or value <= 0:
                raise ValueError(line)
            result[name] = value
    if list(result) != [*expected, total]:
        raise ValueError(f"Incomplete or reordered output: {list(result)}")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=["octane", "web"])
    parser.add_argument("--otter", type=Path)
    parser.add_argument("--before", type=Path)
    parser.add_argument("--node", type=Path, default=shutil.which("node"))
    parser.add_argument("--bun", type=Path, default=shutil.which("bun"))
    parser.add_argument("--jsc", type=Path, default=JSC)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--engines", nargs="+", choices=("base", "otter", "node", "bun", "jsc"),
                        help="Restrict execution, e.g. to repeat one failed process")
    parser.add_argument("--timeout", type=int, default=600)
    parser.add_argument("--check", action="store_true", help="Skip Darwin process counters")
    parser.add_argument("--prepare", type=Path, help="Write the standalone entry to a directory and exit")
    args = parser.parse_args()
    if min(args.rounds, args.timeout) < 1:
        parser.error("rounds and timeout must be positive")
    if args.prepare:
        args.prepare.mkdir(exist_ok=True, parents=True)
        print(prepare(args.prepare, args.suite))
        return 0
    failed = False
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        entry = prepare(work, args.suite)
        entry_sha = sha(entry)
        commands = {}
        if args.before:
            commands["base"] = [args.before]
        if args.otter:
            commands["otter"] = [args.otter]
        for engine in ("node", "bun", "jsc"):
            path = getattr(args, engine)
            if path and path.is_file():
                commands[engine] = [path]
        if args.engines:
            missing = set(args.engines).difference(commands)
            if missing:
                parser.error(f"Unavailable engines: {sorted(missing)}")
            commands = {key: cmd for key, cmd in commands.items() if key in args.engines}
        if not commands:
            parser.error("Supply an engine executable")
        for name, cmd in commands.items():
            if not cmd[0].is_file():
                parser.error(f"Missing {name} executable: {cmd[0]}")
        binaries = {name: sha(command[0]) for name, command in commands.items()}
        names = list(commands)
        for i in range(args.rounds):
            offset = i % len(names)
            order = names[offset:] + names[:offset]
            if (i // len(names)) % 2:
                order.reverse()
            for name in order:
                cmd = [*commands[name], entry]
                cmd[0] = cmd[0].absolute()
                row = execute([str(item) for item in cmd], args.timeout, timed=not args.check)
                row.update(name=name, sha256=binaries[name], entry=entry.name,
                           entrySha256=entry_sha, suite=args.suite, round=i,
                           commit=OCTANE if args.suite == "octane" else WEB)
                try:
                    if row["timeout"] or row["exit"]:
                        raise ValueError("timeout" if row["timeout"] else "process failure")
                    if not args.check and not (row.get("footprintBytes") and row.get("instructions")):
                        raise ValueError("missing Darwin counters")
                    row["scores"] = scores(args.suite, row["stdout"])
                    row["status"] = "ok"
                except ValueError as exc:
                    row.update(status="failed", reason=str(exc))
                    failed = True
                print(json.dumps(row), flush=True)
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
