"""Render round medians and compatibility coverage for the web benchmarks."""
from collections import Counter, defaultdict
from statistics import median


def note_failure(row, result):
    details = row["stderr"].splitlines()
    if details and not details[0].startswith("time:") and " real " not in details[0]:
        for line in details:
            line = line.strip()
            if line.startswith(("Error:", "TypeError:", "ReferenceError:", "SyntaxError:")):
                return line
        return details[0].strip()
    error = result.get("error")
    if isinstance(error, dict):
        return "unexpected HTTP " + str(error["httpStatus"])
    return error


def display(results, minimum):
    groups = defaultdict(list)
    for row in results:
        groups[row["track"], row["case"], row.get("scenario", ""), row["engine"]].append(row)

    def metric(track, case, scenario, engine):
        rows = groups[track, case, scenario, engine]
        good = []
        errors = Counter()
        for row in rows:
            result = row["result"] if track == "http" else row
            if result["status"] != "ok":
                errors[result["status"]] += 1
                reason = note_failure(row, result)
                if reason:
                    reasons[engine, case].add(reason)
            elif track == "http" and scenario != "cold":
                good.append((result["rps"], result["p95Ms"], row.get("footprintBytes"),
                             row.get("rssBytes"), result.get("cpuUsPerRequest"),
                             result.get("instructionsPerRequest")))
            else:
                elapsed = result["firstResponseMs"] if track == "http" else result["ms"]
                good.append((elapsed, None, row.get("footprintBytes"), row.get("rssBytes"), None, None))
        key = engine, track
        possible[key] += 1
        if len(good) < minimum:
            return ", ".join(f"{name} {count}" for name, count in sorted(errors.items())) or "—"
        covered[key] += 1
        timings, p95s, memory, resident, cpu, instructions = zip(*good)
        duration = f"{median(timings):.3f} [{min(timings):.3f}–{max(timings):.3f}]"
        if p95s[0] is not None:
            duration = f"{median(timings):.0f} [{min(timings):.0f}–{max(timings):.0f}], p95 {median(p95s):.2f} ms"
        measured_cpu = [value for value in cpu if value is not None]
        if measured_cpu:
            duration += f", {median(measured_cpu):.0f} µs CPU/req"
        retired = [value for value in instructions if value is not None]
        if retired:
            duration += f", {median(retired):.0f} insn/req"
        footprint = [value for value in memory if value is not None]
        if footprint:
            duration += f", {median(footprint) / 2**20:.0f} MiB phys"
        rss = [value for value in resident if value is not None]
        if rss:
            duration += f", {median(rss) / 2**20:.0f} MiB RSS"
        return f"{duration}, {len(good)}/{len(rows)}"

    covered = Counter()
    possible = Counter()
    reasons = defaultdict(set)
    keyset = sorted({key[:3] for key in groups})
    for track, engines in (("http", ("otter", "node26", "bun")),
                           ("portable", ("otter", "jsc", "node26", "bun"))):
        cases = [key for key in keyset if key[0] == track]
        if not cases:
            continue
        if any(key[0] == track and key[-1] == "before" for key in groups):
            engines = (*engines, "before")
        print()
        print("HTTP cold ms or warm requests/s [range], p95, server CPU, peak memory, rounds" if track == "http"
              else "Portable cold ms or warm ms/op [range], peak memory, rounds")
        print("| Scenario | " + " | ".join(engines) + " |")
        print("|" + " --- |" * (1 + len(engines)))
        for kind, case, scenario in cases:
            label = f"{case} {scenario}".strip()
            cells = [metric(kind, case, scenario, engine) for engine in engines]
            print(f"| {label} | " + " | ".join(cells) + " |")
        print()
        print("Coverage " + ", ".join(f"{engine} {covered[engine, track]}/{possible[engine, track]}"
                                      for engine in engines))
    for (engine, case), names in sorted(reasons.items()):
        print(f"{engine} {case} — " + " / ".join(sorted(names)))
