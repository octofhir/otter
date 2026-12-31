"""Map compiler-visible unsafe boundaries in the active engine.

Run from any directory. Pass --json for source coordinates and per-crate
counts. The library pass owns shared spans. Test-only means a span first
observed in the test build, including test feature differences. Results
describe default features on the current target. Force warnings only in
this inventory so expected unsafe boundaries are visible too. Normal
builds remain responsible for enforcing forbid and deny policies.

Clippy identifies individual operations in multi-operation blocks. It
doesn't break down every block, so the named call and dereference counts
are lower bounds. Cast lints are independent evidence, not a count of all
casts or a claim that every flagged cast is unsafe. Never sum categories
to estimate a number of distinct hazards.
"""

import argparse
from collections import Counter
import json
from pathlib import Path
import subprocess
import sys
from typing import NamedTuple


ROOT = Path(__file__).resolve().parents[2]
PACKAGES = tuple(f"otter-{name}" for name in ("gc", "vm", "jit", "runtime", "compiler", "bytecode"))
MULTIPLE = "clippy::multiple_unsafe_ops_per_block"
CASTS = (
    "clippy::ptr_as_ptr", "clippy::ptr_cast_constness", "clippy::as_ptr_cast_mut",
    "clippy::transmute_ptr_to_ptr", "clippy::transmute_ptr_to_ref",
    "clippy::transmutes_expressible_as_ptr_casts", "integer_to_ptr_transmutes",
)
BOUNDARIES = {
    "usage of an `unsafe` block": "block",
    "declaration of an `unsafe` function": "function",
    "implementation of an `unsafe` method": "method",
    "declaration of an `unsafe` method": "method",
    "declaration of an `unsafe` trait": "trait",
    "implementation of an `unsafe` trait": "impl",
    "usage of an `unsafe extern` block": "extern",
    "usage of the unsafe `naked` attribute": "naked",
}


class Site(NamedTuple):
    package: str
    file: str
    line: int
    column: int
    end_line: int
    end_column: int
    kind: str
    evidence: str


def site(package, span, kind, evidence):
    return Site(package, span["file_name"], span["line_start"], span["column_start"],
                span["line_end"], span["column_end"], kind, evidence)


def observations(package, diagnostic):
    code = (diagnostic.get("code") or {}).get("code")
    if code not in ("unsafe_code", MULTIPLE, *CASTS):
        return
    message = diagnostic["message"]
    for span in diagnostic["spans"]:
        if not span["is_primary"]:
            continue
        if code == "unsafe_code":
            yield site(package, span, BOUNDARIES.get(message, "other_unsafe"), message)
        elif code == MULTIPLE:
            yield site(package, span, "multi_block", code)
        else:
            yield site(package, span, "pointer_conversion", code)
    if code == MULTIPLE:
        for note in diagnostic["children"]:
            detail = note["message"]
            if "call occurs here" in detail:
                kind = "unsafe_call"
            elif "raw pointer dereference" in detail:
                kind = "raw_deref"
            else:
                kind = "other_operation"
            for span in note["spans"]:
                if span["is_primary"]:
                    yield site(package, span, kind, detail)


def compile_sites(selection):
    command = ["cargo", "clippy", "--locked", "--no-deps", selection, "--message-format=json"]
    for package in PACKAGES:
        command.extend(["-p", package])
    command.append("--")
    for lint in ("unsafe_code", MULTIPLE, *CASTS):
        command.extend(["--force-warn", lint])
    sites = set()
    compiled = set()
    with subprocess.Popen(command, cwd=ROOT, text=True, stdout=subprocess.PIPE) as cargo:
        for line in cargo.stdout:
            event = json.loads(line)
            if event["reason"] not in ("compiler-message", "compiler-artifact"):
                continue
            package = Path(event["manifest_path"]).parent.name
            if package not in PACKAGES or "custom-build" in event["target"]["kind"]:
                continue
            if event["reason"] == "compiler-artifact":
                if selection == "--lib" or event["profile"]["test"]:
                    compiled.add(package)
                continue
            diagnostic = event["message"]
            code = (diagnostic.get("code") or {}).get("code")
            if diagnostic["level"] == "error" or code in ("unknown_lints", "renamed_and_removed_lints"):
                print(diagnostic["rendered"], file=sys.stderr)
                if code in ("unknown_lints", "renamed_and_removed_lints"):
                    raise RuntimeError("audit needs current compiler lint names")
            sites.update(observations(package, diagnostic))
        if status := cargo.wait():
            raise SystemExit(status)
    missing = set(PACKAGES) - compiled
    if missing:
        raise RuntimeError(f"no {selection} artifact for {sorted(missing)}")
    return sites


def summarize(sites):
    counts = {package: Counter() for package in PACKAGES}
    for item in sites:
        counts[item.package][item.kind] += 1
    return {"counts": counts, "sites": [item._asdict() for item in sorted(sites)]}


def report(library, tests):
    return {"library": summarize(library), "test_only": summarize(tests - library)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true", help="emit source spans as JSON")
    options = parser.parse_args()
    result = report(compile_sites("--lib"), compile_sites("--tests"))
    if options.json:
        json.dump(result, sys.stdout, sort_keys=True, indent=2)
        print()
        return
    for selection, data in result.items():
        print(selection)
        for package, counts in data["counts"].items():
            print(f"  {package:<16}", " ".join(f"{k}={v}" for k, v in sorted(counts.items())) or "0")
        files = Counter(s["file"] for s in data["sites"] if s["kind"] == "block")
        for path, count in sorted(files.items(), key=lambda item: (-item[1], item[0]))[:10]:
            print(f"  {count:5} blocks  {path}")
    print("Operation counts cover only compiler-identified multi-operation blocks.")


if __name__ == "__main__":
    main()
