#!/usr/bin/env python3
"""Reduce validated rounds into medians, ranges, coverage, and pairwise indices."""
import argparse
import json
import statistics
from collections import Counter
from pathlib import Path

ENGINES = {"otter": "Otter", "jsc": "JSC", "node26": "Node 26", "bun": "Bun", "before": "Otter до изменений"}
GROUPS = ("source", "documents", "data", "gc")
MIB = 1024 ** 2
METRICS = ("resultMs", "wallMs", "unitMs", "footprintBytes", "rssBytes", "instructions")


def distribution(values):
    if values:
        return dict(median=statistics.median(values), min=min(values), max=max(values), n=len(values))
    return None


def summarize(out):
    lock = json.loads((out / "input-lock.json").read_text())
    suite = lock["protocol"]
    rounds = suite["protocol"]["rounds"]
    raw = [json.loads(line) for line in (out / "raw.jsonl").read_text().splitlines()]
    engines = [name for name in ENGINES if name != "before" or any(row["engine"] == name for row in raw)]
    results = {}

    def analyze(rows):
        return {key: dist for key in METRICS
                if (dist := distribution([row[key] for row in rows if key in row])) is not None}

    for section in ("main", "controls", "cli"):
        for case in suite[section]:
            modes = ("cold", "warm") if section == "main" or case["id"] == "octane-pdfjs" else ("cold",)
            by_mode = {}
            for phase in modes:
                by_engine = {}
                for engine in engines:
                    rows = [row for row in raw if row["case"] == case["id"]
                            and row["phase"] == phase and row["engine"] == engine]
                    good = [row for row in rows if row["status"] == "ok"]
                    evidence = [row for row in rows if row["status"] != "ok"]
                    eligible = len(rows) >= rounds and len(rows) == len(good)
                    by_engine[engine] = dict(
                        eligible=eligible, status=dict(Counter(row["status"] for row in rows)),
                        result=analyze(good), initial=analyze([row for row in good if row["round"] <= rounds]),
                        reverse=analyze([row for row in good if row["round"] > rounds]),
                        errors=sorted({detail.strip().splitlines()[0] for row in evidence
                                       if (detail := row["stderr"] or row["stdout"]).strip()}),
                    )
                by_mode[phase] = by_engine
            results[case["id"]] = dict(case, section=section, phases=by_mode)

    def comparisons(phase, metric, kind="geometric"):
        answer = {}
        for rival in engines[1:]:
            ratios = {}
            groups = {}
            for case in results.values():
                if case["section"] != "main":
                    continue
                rows = case["phases"][phase]
                valid = [rows[engine]["eligible"] and metric in rows[engine]["result"]
                         for engine in ("otter", rival)]
                if all(valid):
                    ratios[case["id"]] = (rows["otter"]["result"][metric]["median"] /
                                          rows[rival]["result"][metric]["median"])
            for group in GROUPS:
                numbers = [ratio for key, ratio in ratios.items() if results[key]["group"] == group]
                groups[group] = dict(n=len(numbers), ratio=statistics.geometric_mean(numbers) if numbers else None)
            if kind == "geometric":
                aggregate = statistics.geometric_mean(item["ratio"] for item in groups.values()) \
                    if all(item["n"] for item in groups.values()) else None
            else:
                aggregate = statistics.median(ratios.values()) if ratios else None
            answer[rival] = dict(ratio=aggregate, n=len(ratios), groups=groups, cases=ratios)
        return answer

    coverage = {engine: sum(all(phase[engine]["eligible"] for phase in value["phases"].values())
                            for value in results.values() if value["section"] == "main")
                for engine in engines}
    tracked_ambient = [row[key] for row in raw for key in ("ambientCpuBefore", "ambientCpuAfter")
                       if row[key] is not None]
    return dict(
        runs=len(raw), ambient=distribution(tracked_ambient), coverage=coverage, cases=results,
        timeIndex={phase: comparisons(phase, metric)
                   for phase, metric in (("cold", "resultMs"), ("warm", "unitMs"))},
        memory={phase: comparisons(phase, "footprintBytes", "median") for phase in ("cold", "warm")},
        rss={phase: comparisons(phase, "rssBytes", "median") for phase in ("cold", "warm")},
    )


def describe(row, metric, divisor=1):
    if not row["eligible"]:
        return " / ".join(f"{name} ×{count}" for name, count in row["status"].items()) or "—"
    dist = row["result"].get(metric)
    if not dist:
        return "—"
    median, lo, hi = (dist[key] / divisor for key in ("median", "min", "max"))
    return f"{median:.2f} [{lo:.2f}–{hi:.2f}]"


def table(out, result):
    engines = list(result["coverage"])
    blocks = ["# Таблицы измерений\n", "В ячейках медиана и диапазон [минимум–максимум]. "
              "Статусы показывают число наблюдений. Пиковая память измерена в МиБ.\n"]
    specs = (
        ("Основной набор, холодное время до результата, мс", "main", "cold", "resultMs", 1),
        ("Основной набор, прогретое время, мс/операцию", "main", "warm", "unitMs", 1),
        ("Основной набор, холодный пик footprint", "main", "cold", "footprintBytes", MIB),
        ("Основной набор, прогретый пик footprint", "main", "warm", "footprintBytes", MIB),
        ("Контрольные, время до результата, мс", "controls", "cold", "resultMs", 1),
        ("Контрольный PdfJS, прогретое время, мс/рендер", "controls", "warm", "unitMs", 1),
        ("CLI tsc, время до завершения, мс", "cli", "cold", "resultMs", 1),
        ("CLI tsc, пиковый footprint", "cli", "cold", "footprintBytes", MIB),
    )
    for title, section, phase, metric, divisor in specs:
        blocks.extend([f"## {title}\n", "| Сценарий | " + " | ".join(ENGINES[e] for e in engines) + " |",
                      "|---|" + "---:|" * len(engines)])
        for case in result["cases"].values():
            if case["section"] != section or phase not in case["phases"]:
                continue
            rows = case["phases"][phase]
            cells = [case["id"], *(describe(rows[engine], metric, divisor) for engine in engines)]
            blocks.append("| " + " | ".join(cells) + " |")
        blocks.append("")
    blocks.extend(["## Подтверждения в обратном порядке\n",
                   "Отношение медиан Otter / соперник. Показаны точечные оценки из пяти исходных "
                   "и двух обратных раундов.\n",
                   "| Сценарий | Фаза | Соперник | Исходные | Обратные |",
                   "|---|---|---|---:|---:|"])
    for case in result["cases"].values():
        for phase, rows in case["phases"].items():
            metric = "unitMs" if phase == "warm" else "resultMs"
            for rival in engines[1:]:
                own, peer = rows["otter"], rows[rival]
                if not (own["eligible"] and peer["eligible"]):
                    continue
                if metric not in own["reverse"] or metric not in peer["reverse"]:
                    continue
                forward, reverse = [own[key][metric]["median"] / peer[key][metric]["median"]
                                    for key in ("initial", "reverse")]
                blocks.append(f"| {case['id']} | {phase} | {rival} | {forward:.3f} | {reverse:.3f} |")
    (out / "tables.md").write_text("\n".join(blocks) + "\n", encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    summary = summarize(args.out)
    (args.out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    table(args.out, summary)
