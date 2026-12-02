#!/usr/bin/env python3
"""Run the pinned real-program suite sequentially on Darwin."""
import argparse
import hashlib
import json
import os
import re
import selectors
import shutil
import signal
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
SUITE = json.loads((HERE / "suite.json").read_text())
PROTOCOL = SUITE["protocol"]
JSC = Path("/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc")
ORDERS = (
    ("otter", "jsc", "bun", "node26"),
    ("jsc", "node26", "otter", "bun"),
    ("node26", "bun", "jsc", "otter"),
    ("bun", "otter", "node26", "jsc"),
)
ENV = {key: value for key, value in os.environ.items()
       if not key.startswith(("OTTER_", "JSC_", "NODE_", "BUN_", "DYLD_"))}
ENV.update(LC_ALL="C", LANG="C", TZ="UTC", NODE_DISABLE_COMPILE_CACHE="1")


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def capture(command, *args):
    return subprocess.check_output([command, *args], text=True, env=ENV).strip()


def ambient_cpu():
    try:
        stats = capture("/bin/ps", "-Ao", "%cpu=,comm=")
    except subprocess.CalledProcessError:
        return None
    return sum(float(cpu) for cpu, path in (row.split(maxsplit=1) for row in stats.splitlines())
               if Path(path).name in {"java", "rustc", "cargo", "clang", "clang++", "ld", "swift-frontend"})


def execute(command, seconds, timed):
    before_cpu = ambient_cpu() if timed else None
    ready = None
    stdout = b""
    with tempfile.TemporaryFile() as stderr, selectors.DefaultSelector() as selector:
        started = time.perf_counter()
        argv = ["/usr/bin/time", "-l", *command] if timed else command
        with subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=stderr, env=ENV, start_new_session=True) as child:
            selector.register(child.stdout, selectors.EVENT_READ)
            timeout = False
            try:
                while selector.get_map():
                    remaining = started + seconds - time.perf_counter()
                    if remaining <= 0:
                        raise subprocess.TimeoutExpired(argv, seconds)
                    for key, _ in selector.select(remaining):
                        chunk = os.read(key.fd, 65536)
                        if not chunk:
                            selector.unregister(key.fileobj)
                            continue
                        stdout += chunk
                        if ready is None and re.search(rb"(?m)^BENCH .*\n", stdout):
                            ready = (time.perf_counter() - started) * 1000
                child.wait(timeout=max(0, started + seconds - time.perf_counter()))
            except subprocess.TimeoutExpired:
                if child.poll() is None:
                    try:
                        os.killpg(child.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                child.wait()
                timeout = True
            wall = (time.perf_counter() - started) * 1000
        stderr.seek(0)
        detail = stderr.read().decode("utf-8", errors="replace")
    stats = {}
    other = []
    for line in detail.splitlines():
        size = re.fullmatch(r"\s*(\d+)\s+(maximum resident set size|peak memory footprint|instructions retired|cycles elapsed)", line)
        cpu = re.fullmatch(r"\s*([\d.]+) real\s+([\d.]+) user\s+([\d.]+) sys", line)
        if size:
            stats[{"maximum resident set size": "rssBytes", "peak memory footprint": "footprintBytes",
                   "instructions retired": "instructions", "cycles elapsed": "cycles"}[size[2]]] = int(size[1])
        elif cpu:
            stats.update(zip(("darwinRealMs", "userMs", "sysMs"), (float(value) * 1000 for value in cpu.groups())))
        elif not re.match(r"^\s*\d+\s+(average |page |swaps|block |messages |signals |.*context switches)", line):
            other.append(line)
    output = stdout.decode("utf-8", errors="replace")
    matches = [line[6:] for line in output.splitlines() if line.startswith("BENCH ")]
    payload = json.loads(matches[0]) if len(matches) == 1 else None
    return dict(exit=child.returncode, timeout=timeout, readyMs=ready, wallMs=wall,
                ambientCpuBefore=before_cpu, ambientCpuAfter=ambient_cpu() if timed else None,
                **stats, payload=payload,
                stdout="\n".join(line for line in output.splitlines() if not line.startswith("BENCH "))[:2000],
                stderr="\n".join(other)[:6000])


def cli_outputs(path):
    pairs = []
    for file in sorted(path.rglob("*")):
        if file.is_file():
            pairs.append([file.relative_to(path).as_posix(), sha(file)])
    return pairs


def status(row, expected):
    if row["timeout"]:
        return "timeout"
    if row["exit"] != 0:
        return "error"
    return "ok" if row["observed"] == expected else "wrong-result"


def current_data(args, commands):
    fnm = shutil.which("fnm")
    versions = {
        "otter": dict(version=capture(commands["otter"][0], "--version"),
                      commit=args.otter_rev, sha256=sha(args.otter)),
        "jsc": dict(version=capture("/usr/libexec/PlistBuddy", "-c", "Print CFBundleVersion",
                                    "/System/Library/Frameworks/JavaScriptCore.framework/Resources/Info.plist"),
                    sha256=sha(JSC)),
        "bun": dict(version=capture(commands["bun"][0], "--version"), sha256=sha(Path(commands["bun"][0]))),
        "node26": dict(versions=json.loads(capture(commands["node26"][0], "-p", "JSON.stringify(process.versions)")),
                       fnm=capture(fnm, "--version"), sha256=sha(Path(commands["node26"][0]))),
    }
    return dict(versions=versions, commands=commands, dateUtc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                os=capture("/usr/bin/sw_vers").splitlines(), machine=capture("/usr/sbin/sysctl",
                    "hw.model", "hw.memsize", "hw.ncpu", "machdep.cpu.brand_string").splitlines(),
                battery=capture("/usr/bin/pmset", "-g", "batt").splitlines(),
                otterRuntime=capture(commands["otter"][0], "info"), environment={
                    "TZ": ENV["TZ"], "LC_ALL": ENV["LC_ALL"],
                    "NODE_DISABLE_COMPILE_CACHE": ENV["NODE_DISABLE_COMPILE_CACHE"],
                }, harness={name: sha(HERE / name) for name in ("run.py", "suite.json")})


def main(args):
    args.out.mkdir(parents=True, exist_ok=True)
    lock = json.loads((args.out / "input-lock.json").read_text())
    if lock["protocol"] != SUITE:
        raise SystemExit("suite.json differs from input lock")
    for name, digest in lock["scripts"].items():
        if sha(args.generated / (name + ".cjs")) != digest:
            raise SystemExit(f"Input lock mismatch for {name}")

    node = capture(shutil.which("fnm"), "exec", "--using=" + args.node, "node", "-p", "process.execPath")
    commands = {"otter": [str(args.otter), "--timeout", "0", "run"],
                "jsc": [str(JSC)], "node26": [node], "bun": [shutil.which("bun")]}
    tsc = args.cache / "node_modules/typescript/lib/tsc.js"
    project = args.generated / "project/tsconfig.json"
    pkg_dir = args.cache / "node_modules/typescript"
    cli_root = args.generated / "cli-outputs"
    cli_root.mkdir(exist_ok=True)

    def js_command(case, mode, engine):
        script = args.generated / f"{case['id']}.{mode}.cjs"
        extra = []
        if case["id"].startswith("octane-") and engine in {"node26", "bun"}:
            extra = [str(args.generated / "global-shell.cjs")]
        if case["id"] == "octane-pdfjs" and engine == "otter" and not args.preliminary_adapters:
            # Octane's PDF.js reads and writes the shell global through top-level this.
            prefix = script.with_name("octane-script-mode.js")
            if not prefix.is_file():
                prefix.write_bytes(b"")
            shell_script = script.with_suffix(".js")
            if not shell_script.is_file() or sha(shell_script) != sha(script):
                shell_script.write_bytes(script.read_bytes())
            extra = [str(prefix)]
            script = shell_script
        return [*commands[engine], *extra, str(script)]

    def cli_command(engine, out):
        if engine == "jsc":
            return [str(JSC), str(tsc), "--", "--project", str(project), "--outDir", str(out), "--pretty", "false"]
        command = commands[engine]
        if engine == "otter":
            readable = [args.generated / "project", pkg_dir]
            if not args.preliminary_adapters:
                readable.append(out)
            command = [str(args.otter), "--timeout", "0",
                       "--allow-read=" + ",".join(map(str, readable)),
                       "--allow-write=" + str(out), "run"]
        return [*command, str(tsc), "--project", str(project), "--outDir", str(out), "--pretty", "false"]

    def verify_reference(command):
        row = execute(command, 75, False)
        if row["exit"] or row["payload"] is None:
            raise SystemExit(f"Reference failed for {command}: {row}")
        return row["payload"]["hashes"]

    oracle_path = args.out / "oracles.json"
    if not oracle_path.exists():
        oracles = {}
        for case in SUITE["main"] + SUITE["controls"]:
            name = case["id"]
            modes = ("cold", "warm") if name == "octane-pdfjs" else ("cold",)
            for mode in modes:
                oracles[f"{name}.{mode}"] = verify_reference(js_command(case, mode, "node26"))
        oracles["json-live.cold"] = verify_reference(js_command({"id": "json-live"}, "oracle", "node26"))
        with tempfile.TemporaryDirectory(dir=cli_root, prefix="ref-") as out:
            row = execute(cli_command("node26", Path(out)), 75, False)
            expected = cli_outputs(Path(out))
            if row["exit"] or not expected:
                raise SystemExit(f"Reference tsc failed: {row}")
            oracles["tsc-zod.cold"] = expected
        oracle_path.write_text(json.dumps(oracles, indent=2, sort_keys=True) + "\n")
    oracles = json.loads(oracle_path.read_text())
    if args.oracle_only:
        return

    metadata = args.out / "environment.json"
    if not metadata.exists():
        metadata.write_text(json.dumps(current_data(args, commands), indent=2) + "\n")
    else:
        old = json.loads(metadata.read_text())
        if old["commands"] != commands or old["versions"]["otter"]["sha256"] != sha(args.otter):
            raise SystemExit("Cannot append rounds with different runtimes")

    raw = args.out / "raw.jsonl"
    previous = [json.loads(line) for line in raw.read_text().splitlines()] if raw.exists() else []
    keys = {(row["case"], row["phase"], row["round"], row["engine"]) for row in previous}

    def trial(case, mode, round_no, order, engine, section):
        name = case["id"]
        key = (name, mode, round_no, engine)
        if key in keys:
            return
        timeout = PROTOCOL["coldTimeoutSeconds" if mode == "cold" else "warmTimeoutSeconds"]
        if section == "cli":
            with tempfile.TemporaryDirectory(dir=cli_root, prefix="trial-") as target:
                command = cli_command(engine, Path(target))
                row = execute(command, timeout, True)
                row["observed"] = cli_outputs(Path(target))
            expected = oracles[f"{name}.cold"]
        else:
            command = js_command(case, mode, engine)
            row = execute(command, timeout, True)
            values = oracles.get(f"{name}.{mode}", oracles[f"{name}.cold"])
            row["observed"] = row["payload"].pop("hashes") if row["payload"] is not None else None
            if mode == "warm" and section == "main":
                expected = [values[i % len(values)] for i in range(case["warmup"] + case["count"])]
            else:
                expected = values[:1] if name == "json-live" else values
        row.update(case=name, phase=mode, section=section, round=round_no,
                   engine=engine, order=list(order), command=command)
        row["status"] = status(row, expected)
        if row["status"] == "ok":
            if mode == "warm":
                row["unitMs"] = row["payload"]["workMs"] / row["payload"]["count"]
            row["resultMs"] = row["readyMs"] if row["readyMs"] is not None else row["wallMs"]
        with raw.open("a", encoding="utf-8") as output:
            output.write(json.dumps(row, ensure_ascii=False, separators=(",", ":")) + "\n")
        previous.append(row)
        keys.add(key)
        print(name, mode, round_no, engine, row["status"], round(row["wallMs"], 1), flush=True)

    selected = [name for name in args.sections.split(",")]
    cases = [(section, case) for section in selected for case in SUITE[section]
             if not args.case or case["id"] in args.case]
    if not cases:
        raise SystemExit("No scenarios selected")

    def modes_for(section, case):
        return ("cold", "warm") if section == "main" or case["id"] == "octane-pdfjs" else ("cold",)

    base_rounds = PROTOCOL["rounds"]
    for i in range(base_rounds):
        for j, (section, case) in enumerate(cases):
            modes = modes_for(section, case)
            if (i + j) % 2:
                modes = tuple(reversed(modes))
            for mode in modes:
                order = ORDERS[(i + j) % len(ORDERS)]
                for engine in order:
                    trial(case, mode, i + 1, order, engine, section)

    for j, (section, case) in enumerate(cases):
        for mode in modes_for(section, case):
            metric = "unitMs" if mode == "warm" else "resultMs"
            groups = {engine: [row[metric] for row in previous
                               if row["case"] == case["id"] and row["phase"] == mode
                               and row["round"] <= base_rounds and row["status"] == "ok"
                               and row["engine"] == engine] for engine in commands}
            if len(groups["otter"]) != base_rounds:
                continue
            own = statistics.median(groups["otter"])
            close = any(max(own, statistics.median(others)) / min(own, statistics.median(others))
                        <= PROTOCOL["closeRatio"] for name, others in groups.items()
                        if name != "otter" and len(others) == base_rounds)
            if close:
                for i in range(PROTOCOL["reverseRounds"]):
                    order = tuple(reversed(ORDERS[(base_rounds - 1 - i + j) % len(ORDERS)]))
                    for engine in order:
                        trial(case, mode, base_rounds + 1 + i, order, engine, section)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--otter", type=Path, required=True)
    parser.add_argument("--otter-rev", required=True)
    parser.add_argument("--node", default="26.14.0")
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument("--generated", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--sections", default="main,controls,cli")
    parser.add_argument("--case", action="append", help="Run only the named scenario. Can be repeated.")
    parser.add_argument("--oracle-only", action="store_true")
    parser.add_argument("--preliminary-adapters", action="store_true",
                        help="Reproduce initial PDF CommonJS and CLI permissions observations.")
    options = parser.parse_args()
    for name in ("otter", "cache", "generated", "out"):
        setattr(options, name, getattr(options, name).resolve())
    main(options)
