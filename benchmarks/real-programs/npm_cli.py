#!/usr/bin/env python3
"""Compare unmodified npm binaries, arguments, redirected input and full stdout."""
import argparse
import hashlib
import json
import shutil
import tempfile
from pathlib import Path

from prepare import HEAD, ROOT, WEB, git_file
from run import HERE, execute, sha


def programs(lock):
    checkout = ROOT / "benchmarks/.suite-cache/web-tooling-benchmark"
    scripts = "node_modules/"
    yield "acorn", [scripts + "acorn/bin/acorn", "--ecma2022", "--compact", "-"], \
        git_file(checkout, WEB, "third_party/jquery-3.2.1.js")
    yield "terser", [scripts + "terser/bin/terser", "-c", "-m"], \
        git_file(checkout, WEB, "third_party/backbone-1.1.0.js")
    yield "marked", [scripts + "marked/bin/marked.js"], \
        git_file(ROOT, HEAD, "docs/site/src/content/docs/engine/architecture.md")
    versions = sorted({p["version"] for p in lock["packages"].values() if "version" in p})
    yield "semver", [scripts + "semver/bin/semver.js", "-r", ">=1 <4", *versions], b""
    yield "tsc-version", [scripts + "typescript/bin/tsc", "--version"], b""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", required=True, type=Path)
    parser.add_argument("--otter", required=True, type=Path)
    parser.add_argument("--before", type=Path)
    parser.add_argument("--node", type=Path, default=shutil.which("node"))
    parser.add_argument("--bun", type=Path, default=shutil.which("bun"))
    parser.add_argument("--rounds", type=int, default=8)
    parser.add_argument("--check", action="store_true", help="Skip macOS process counters")
    args = parser.parse_args()
    if not args.node or args.rounds < 1:
        parser.error("Supply Node and a positive round count")
    root = args.cache.resolve()
    lock = json.loads((HERE / "package-lock.json").read_text())
    for package, spec in lock["packages"].items():
        if not package or spec.get("optional"):
            continue
        manifest = root / package / "package.json"
        if not manifest.is_file() or json.loads(manifest.read_text())["version"] != spec["version"]:
            parser.error(f"Install {package} at the version from the real-program lock")
    engines = {name: path.absolute() for name, path in [
        ("otter", args.otter), ("node", args.node), ("before", args.before), ("bun", args.bun)
    ] if path}
    hashes = {name: sha(binary) for name, binary in engines.items()}
    cases = list(programs(lock))
    expected = {}
    for name, command, data in cases:
        with tempfile.TemporaryFile() as stream:
            stream.write(data)
            stream.seek(0)
            ref = execute([engines["node"], *command], 60, False, stdin=stream, cwd=root)
        if ref["timeout"] or ref["exit"] or not ref["stdoutBytes"]:
            raise SystemExit(f"Reference failed on {name} {ref['stderr']}")
        expected[name] = ref["stdoutSha256"]

    failed = False
    for i in range(args.rounds):
        for j, (name, command, data) in enumerate(cases):
            order = list(engines)
            start = (i + j) % len(order)
            order = order[start:] + order[:start]
            if (i // len(order)) % 2:
                order.reverse()
            with tempfile.TemporaryFile() as stream:
                stream.write(data)
                for engine in order:
                    stream.seek(0)
                    row = execute([engines[engine], *command], 60, not args.check,
                                  stdin=stream, cwd=root)
                    ok = (not row["timeout"] and row["exit"] == 0
                          and row["stdoutSha256"] == expected[name]
                          and (args.check or (row.get("footprintBytes") and row.get("instructions"))))
                    row.update(engine=engine, case=name, command=command, round=i + 1,
                               order=order, sha256=hashes[engine],
                               stdinSha256=hashlib.sha256(data).hexdigest(),
                               expected=expected[name], status="ok" if ok else "failed")
                    print(json.dumps(row), flush=True)
                    failed |= not ok
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
