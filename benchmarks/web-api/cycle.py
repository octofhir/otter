"""Compare flight API protocols and portable controls on Darwin. See README."""
import argparse
import csv
import importlib.util
import json
from itertools import product
import shutil
import subprocess
from pathlib import Path

import psutil
from h2.exceptions import H2Error

import run as web
from cycle_catalog import prepare_catalog
from cycle_h2 import Client, multiplex_wave

HERE = Path(__file__).resolve().parent
REAL = HERE.parent / "real-programs"
spec = importlib.util.spec_from_file_location("real_programs", REAL / "run.py")
real = importlib.util.module_from_spec(spec)
spec.loader.exec_module(real)


def prepare(args):
    work = args.work
    flights = args.inputs / "flights-10k.json"
    weather = args.inputs / "seattle-weather.csv"
    expected = {flights: web.MANIFEST["input"]["sha256"],
                weather: "0845078a290b48e3149ab8639966824110a251db4e06fc144c06ebb534af23be",
                work / "package-lock.json": web.sha(HERE / "package-lock.json")}
    for path, digest in expected.items():
        if web.sha(path) != digest:
            raise ValueError(f"Input checksum differs for {path}")
    for base in ("application", "server-core"):
        shutil.copyfile(HERE / f"{base}.mjs", work / f"{base}.mjs")
        subprocess.run([work / "node_modules/.bin/esbuild", f"{base}.mjs", "--format=cjs",
                        "--platform=node", f"--outfile={base}.cjs"], cwd=work, check=True)
    for ext, prefix in (("mjs", "export default "), ("cjs", "module.exports = ")):
        entry = f"cycle-server.{ext}"
        shutil.copyfile(HERE / entry, work / entry)
        (work / f"flight-data.{ext}").write_text(prefix + json.dumps(flights.read_text()) + ";\n")
    with weather.open() as stream:
        records = list(csv.DictReader(stream))
    for row in records:
        for key in ("precipitation", "temp_max", "temp_min", "wind"):
            row[key] = float(row[key])
    feed = "\n".join(json.dumps(records[i:i+64], separators=(",", ":")) for i in range(0, len(records), 64))
    scripts = {}
    for phase, warmup, count in (("cold", 0, 1), ("warm", 12, 120)):
        ndjson = work / f"ndjson.{phase}.cjs"
        ndjson.write_text(f"const count={count}, warmup={warmup}, weatherFeed={json.dumps(feed)};\n" +
                          (HERE / "ndjson.js").read_text())
        scripts["ndjson", phase] = ndjson
        for case in ("acorn-jquery", "json-live"):
            scripts[case, phase] = args.generated / f"{case}.{phase}.cjs"
    return json.loads(flights.read_text()), scripts


def cpu_time(pid):
    times = psutil.Process(pid).cpu_times()
    return times.user + times.system


def rss_bytes(pid):
    return psutil.Process(pid).memory_info().rss


def run(args):
    flights, scripts = prepare(args)
    if args.steady_http or args.multiplex_h2 or args.catalog or args.route:
        scripts = {}
    node = web.capture("fnm", "exec", "--using=26.14.0", "node", "-p", "process.execPath")
    engines = {"bun": [shutil.which("bun")]}
    if args.before:
        engines = {"before": [str(args.before)], **engines, "node": [node], "jsc": [str(web.JSC)]}
    if args.after:
        engines["after"] = [str(args.after)]
    otter_engines = {"before", "after"}
    for label, binary in args.intermediate:
        if label in engines or label in otter_engines:
            raise ValueError(f"Duplicate engine label {label!r}")
        engines[label] = [str(Path(binary).resolve())]
        otter_engines.add(label)
    oracles = {}
    for key, path in scripts.items():
        ref = real.execute([node, str(path)], 75, False)
        if ref["timeout"] or ref["exit"] or not ref["payload"]:
            raise RuntimeError(f"Reference failed for {path}: {ref['stderr']}")
        oracles[key] = ref["payload"]["hashes"]
    metadata = {"commands": engines, "sha256": {k: web.sha(Path(v[0])) for k, v in engines.items()},
                "scripts": {str(p): web.sha(p) for p in scripts.values()},
                "dependencies": json.loads((args.work / "package.json").read_text()),
                "inputLock": web.sha(args.work / "package-lock.json")}
    load_size = dict(clients=2, warmup=400, count=1200) if args.steady_http or args.catalog else dict(clients=1, warmup=36, count=120)
    if args.multiplex_h2:
        load_size = dict(clients=8, warmup=600, count=2400)
        metadata["multiplexClient"] = {"sha256": web.sha(HERE / "multiplex-h2.cjs"), "executable": node}
    requests, _ = web.fixtures(flights, held_out=args.held_out)
    if args.catalog:
        requests = prepare_catalog(args.catalog, args.work)
        metadata["catalog"] = {"name": args.catalog.name, "sha256": web.sha(args.catalog),
                               "inputModuleSha256": web.sha(args.work / "catalog-data.json")}
    metadata["reverse"] = args.reverse
    metadata["load"] = load_size
    metadata["httpFixtures"] = "held-out" if args.held_out else "original"
    metadata["versions"] = {key: web.capture(cmd[0], "--version") for key, cmd in engines.items() if key != "jsc"}
    if "jsc" in engines:
        metadata["versions"]["jsc"] = web.capture("/usr/libexec/PlistBuddy", "-c", "Print CFBundleVersion",
                                                  str(web.JSC_FRAMEWORK / "Resources/Info.plist"))
    metadata["versions"]["fnm"] = web.capture("fnm", "--version")
    metadata["inputs"] = {name: web.sha(args.inputs / name) for name in ("flights-10k.json", "seattle-weather.csv")}
    metadata["host"] = web.capture("/usr/sbin/sysctl", "hw.model", "machdep.cpu.brand_string")
    metadata["serverModules"] = {p.name: web.sha(p) for p in args.work.iterdir()
                                 if p.suffix in (".mjs", ".cjs") and not p.name.startswith("ndjson.")}
    args.out.mkdir(parents=True, exist_ok=False)
    (args.out / "metadata.json").write_text(json.dumps(metadata, indent=2))
    (args.out / "oracles.json").write_text(json.dumps({"/".join(k): v for k, v in oracles.items()}))
    (args.out / "http-oracles.json").write_text(json.dumps({
        name: [dict(method=req.method, path=req.path, status=req.status, responseSha256=req.response_sha256,
                    canonicalStatusBodySha256=req.expected) for req in group]
        for name, group in requests.items()
    }, indent=2))
    def run_multiplex_wave(port, jobs, clients, connect, receive):
        return multiplex_wave(node, port, jobs, clients, 30)

    failures = 0
    upstream = web.upstream_server(flights)
    try:
        with (args.out / "raw.jsonl").open("x", buffering=1) as log:
            for rnd in range(args.rounds):
                for idx, ((case, phase), script) in enumerate(scripts.items()):
                    for engine in web.rotate(tuple(engines), rnd + idx, args.reverse != (rnd >= 5)):
                        command = engines[engine] + [str(script)]
                        row = real.execute(command, 75, True)
                        payload = row.pop("payload") or {}
                        row["observed"] = payload.pop("hashes", [])
                        row["status"] = real.status(row, oracles[case, phase])
                        if row["status"] == "ok":
                            del row["observed"]
                            row["ms"] = row["readyMs"] if phase == "cold" else payload["workMs"] / payload["count"]
                        failures += row["status"] != "ok"
                        print(json.dumps(dict(row, case=case, phase=phase, engine=engine, round=rnd + 1)), file=log)
                servers = product(("hono", "fastify"), ("h1", "h2"), ("mjs", "cjs"))
                if args.steady_http or args.catalog:
                    servers = product(("hono", "fastify"), ("h1",), ("cjs",))
                if args.multiplex_h2:
                    servers = product(("hono", "fastify"), ("h2",), ("cjs",))
                pool = tuple(e for e in engines if e != "jsc")
                for framework, proto, ext in servers:
                    entry = str(args.work / f"cycle-server.{ext}")
                    routes = ("lookup", "batch") if args.steady_http else ("lookup", "batch", "fanout")
                    if args.catalog:
                        entry = str(args.work / "catalog.cjs")
                        routes = ("catalog",)
                    for idx, route in enumerate(routes):
                        if args.route and route != args.route:
                            continue
                        load = dict(id=route, **load_size)
                        if args.catalog:
                            load["coldRequest"] = route
                        for engine in web.rotate(pool, rnd + idx, args.reverse != (rnd >= 5)):
                            cmd = engines[engine].copy()
                            if engine in otter_engines:
                                cmd += ["--timeout", "0", "--allow-net=127.0.0.1", "run"]
                            cmd += [entry, framework, proto, str(upstream.server_port)]
                            options = dict(connect=Client, receive=Client.receive) if proto == "h2" else {}
                            if args.multiplex_h2:
                                options["run_wave"] = run_multiplex_wave
                            try:
                                row = web.http_trial(cmd, args.work, requests, load, True,
                                                     cpu_time=cpu_time, rss_bytes=rss_bytes, **options)
                            except (H2Error, psutil.Error, OSError) as error:
                                row = dict(result=dict(status="error", error=str(error)))
                            failures += row["result"]["status"] != "ok"
                            print(json.dumps(dict(row, case=f"{framework}.{ext}.{proto}", phase=route,
                                                  engine=engine, cmd=cmd, round=rnd + 1)), file=log)
    finally:
        upstream.shutdown()
        upstream.server_close()
    return int(failures != 0)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("work", "generated", "inputs", "out"):
        parser.add_argument("--" + arg, type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--before", type=lambda p: Path(p).resolve(),
                        help="include the baseline, Node and JSC controls")
    parser.add_argument("--route", choices=("lookup", "batch", "fanout"),
                        help="measure one flight route and omit standalone programs")
    parser.add_argument("--after", type=lambda p: Path(p).resolve())
    parser.add_argument("--intermediate", nargs=2, metavar=("LABEL", "BINARY"), action="append", default=[],
                        help="include a separately built Otter to isolate part of a change (repeatable)")
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--reverse", action="store_true",
                        help="reverse every round's engine order for a paired repeat")
    protocol = parser.add_mutually_exclusive_group()
    protocol.add_argument("--multiplex-h2", action="store_true",
                          help="run the three routes on eight concurrent streams of one HTTP/2 session")
    protocol.add_argument("--catalog", type=Path,
                          help="serve 64-message pages from a TypeScript diagnostic catalog over HTTP/1.1")
    protocol.add_argument("--steady-http", action="store_true",
                        help="compare Hono and Fastify HTTP/1.1 GET and POST using two persistent clients")
    parser.add_argument("--held-out", action="store_true",
                        help="use a second set of 20 flight IDs and validate 32 flights per POST")
    args = parser.parse_args()
    if not (args.before or args.after):
        parser.error("provide --after or --before")
    if args.route and (args.catalog or (args.steady_http and args.route == "fanout")):
        parser.error("the selected route is unavailable in this workload")
    if args.rounds < 1:
        parser.error("rounds must be positive")
    raise SystemExit(run(args))
