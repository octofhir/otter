"""Render cycle.py raw JSONL as a Markdown table, including incomplete sets."""
import argparse
import json
import statistics
from collections import defaultdict
from pathlib import Path


def spread(values):
    if not values:
        return "—"
    return f"{statistics.median(values):.2f} [{min(values):.2f}–{max(values):.2f}]"


def render(path):
    rows = defaultdict(list)
    with path.open() as source:
        for line in source:
            row = json.loads(line)
            rows[row["case"], row["phase"], row["engine"]].append(row)
    print("| Case | Phase/route | Engine | OK/total | ms/op or req/s | p50 ms | p95 ms |"
          " CPU µs/req | M instructions/req (lifetime) | Peak RSS MiB | First verified lookup ms |")
    print("|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|")
    for (case, phase, engine), group in sorted(rows.items()):
        values = defaultdict(list)
        passed = 0
        for row in group:
            result = row.get("result", row)
            startup = row.get("startup", {})
            if result["status"] != "ok" or startup.get("status", "ok") != "ok":
                continue
            passed += 1
            for key in ("ms", "rps", "p50Ms", "p95Ms", "warmCpuUs"):
                if key in result:
                    values[key].append(result[key])
            if "instructionsPerRequest" in result:
                values["millions"].append(result["instructionsPerRequest"] / 1e6)
            if "rssBytes" in row:
                values["rss"].append(row["rssBytes"] / 2**20)
            if "firstResponseMs" in startup:
                values["first"].append(startup["firstResponseMs"])
        timings = values["ms"] or values["rps"]
        cells = [case, phase, engine, f"{passed}/{len(group)}", spread(timings)]
        cells.extend(spread(values[key]) for key in ("p50Ms", "p95Ms", "warmCpuUs", "millions", "rss", "first"))
        print("| " + " | ".join(cells) + " |")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("raw", type=Path)
    render(parser.parse_args().raw)
