"""Count compiler-reported unsafe sites in the active GC and VM libraries."""

from collections import Counter
import json
from pathlib import Path
import subprocess
import sys


def audit(package: str) -> int:
    root = Path(__file__).resolve().parents[2]
    command = [
        "cargo", "rustc", "-p", package, "--lib",
        "--message-format=json", "--", "-Wunsafe-code",
    ]
    kinds = Counter()
    files = Counter()
    with subprocess.Popen(command, cwd=root, text=True, stdout=subprocess.PIPE) as cargo:
        for line in cargo.stdout:
            event = json.loads(line)
            if event["reason"] != "compiler-message":
                continue
            diagnostic = event["message"]
            if (diagnostic["code"] or {}).get("code") != "unsafe_code":
                print(diagnostic["rendered"], file=sys.stderr)
                continue
            primary = next(span for span in diagnostic["spans"] if span["is_primary"])
            kinds[diagnostic["message"]] += 1
            files[primary["file_name"]] += 1
        if status := cargo.wait():
            return status
    print(f"{package}:")
    for counts in (kinds, files):
        for name, count in sorted(counts.items(), key=lambda item: (-item[1], item[0])):
            print(f"{count:4}  {name}")
    print(f"{sum(files.values()):4}  total diagnostics")
    return 0


if __name__ == "__main__":
    sys.exit(audit("otter-gc") or audit("otter-vm"))
