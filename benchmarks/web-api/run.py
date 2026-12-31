#!/usr/bin/env python3
"""Validate and compare real HTTP work using an external HTTP/1.1 client."""
import argparse
import concurrent.futures
import hashlib
import http.client
import http.server
import json
import os
import selectors
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
from report import display

MANIFEST = json.loads((HERE / "manifest.json").read_text())
PROTOCOL = MANIFEST["protocol"]
HOST = "127.0.0.1"
JSC_FRAMEWORK = Path("/System/Library/Frameworks/JavaScriptCore.framework")
JSC = JSC_FRAMEWORK / "Versions/A/Helpers/jsc"
HTTP_ENGINES = ("otter", "node26", "bun")
PORTABLE_ENGINES = ("otter", "jsc", "node26", "bun")
ENV = {key: value for key, value in os.environ.items()
       if not key.startswith(("OTTER_", "JSC_", "NODE_", "BUN_", "DYLD_"))}
ENV.update(LC_ALL="C", LANG="C", TZ="UTC", NODE_DISABLE_COMPILE_CACHE="1")


def capture(command, *args):
    return subprocess.check_output([command, *args], text=True, env=ENV).strip()


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def process_stats(stderr):
    stats = {}
    for line in stderr.splitlines():
        label = line.split()
        if len(label) == 6 and label[1::2] == ["real", "user", "sys"]:
            real, user, system = map(float, label[::2])
            stats.update(processWallMs=real * 1000,
                         processUserCpuMs=user * 1000, processSysCpuMs=system * 1000)
        if label and label[0].isdigit():
            for suffix, key in (("maximum resident set size", "rssBytes"),
                                ("peak memory footprint", "footprintBytes"),
                                ("instructions retired", "instructions")):
                if line.strip().endswith(suffix):
                    stats[key] = int(label[0])
    return stats


def environment(args, commands):
    return {
        "otterBaseCommit": args.otter_rev,
        "commands": commands,
        "versions": {
            "otter": capture(commands["otter"][0], "--version"),
            "jsc": capture("/usr/libexec/PlistBuddy", "-c", "Print CFBundleVersion",
                           str(JSC_FRAMEWORK / "Resources/Info.plist")),
            "node26": json.loads(capture(commands["node26"][0], "-p", "JSON.stringify(process.versions)")),
            "bun": capture(commands["bun"][0], "--version"),
            "fnm": capture(shutil.which("fnm"), "--version"),
            "esbuild": capture(args.esbuild, "--version"),
        },
        "sha256": {engine: sha(Path(command[0])) for engine, command in commands.items()},
        "host": capture("/usr/sbin/sysctl", "hw.model", "hw.ncpu", "hw.memsize", "machdep.cpu.brand_string").splitlines(),
        "os": capture("/usr/bin/sw_vers").splitlines(),
    }


def encode(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=True).encode()


def digest(status, body):
    canonical = json.dumps(body, sort_keys=True, separators=(",", ":"), ensure_ascii=True)
    return hashlib.sha256(f"{status}\n{canonical}".encode()).hexdigest()


@dataclass(frozen=True)
class Request:
    method: str
    path: str
    body: bytes | None
    expected: str
    status: int
    response_sha256: str


def summarize(flights):
    return dict(count=len(flights), miles=sum(f["distance"] for f in flights),
                delay=sum(f["delay"] for f in flights))


def upstream_parts(flight):
    return {
        "route": {key: flight[key] for key in ("origin", "destination", "distance")},
        "delay": {"minutes": flight["delay"]},
    }


def fixtures(flights, *, held_out=False):
    requests = {name: [] for name in ("health", "lookup", "search", "batch", "invalid", "fanout")}
    portable = {name: [] for name in MANIFEST["portable"]}

    def add(name, path, status, output, body=None):
        method = "POST" if body is not None else "GET"
        requests[name].append(Request(method, path, encode(body) if body is not None else None,
                                      digest(status, output), status, hashlib.sha256(encode(output)).hexdigest()))

    first, stride, batch_size = (109, 487, 32) if held_out else (857, 431, 24)
    for seed in range(20):
        index = first + seed * stride
        flight = flights[index]
        origin = flight["origin"]
        matches = [item for item in flights if item["origin"] == origin]
        batch = flights[index:index + batch_size]
        invalid = [dict(batch[0], distance=0, destination="X"), *batch[1:]]
        search = {"origin": origin, **summarize(matches), "flights": matches[:16]}
        issues = {"issues": [{"path": ["flights", 0, key], "code": "too_small"}
                             for key in ("distance", "destination")]}
        parts = upstream_parts(flight)
        add("health", "/health", 200, {"ready": True})
        add("lookup", f"/flights/id/{index}", 200, flight)
        add("search", f"/flights?origin={origin}", 200, search)
        add("batch", "/flights", 200, summarize(batch), {"flights": batch})
        add("invalid", "/flights", 422, issues, {"flights": invalid})
        add("fanout", f"/dashboard/{index}", 200, {"plane": parts["route"], "delay": parts["delay"]})
        portable["search"].append(origin)
        portable["batch"].append(encode({"flights": batch}).decode())
        portable["invalid"].append(encode({"flights": invalid}).decode())
    return requests, portable


def upstream_server(flights):
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def setup(self):
            super().setup()
            self.request.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

        def handle(self):
            try:
                super().handle()
            except (BrokenPipeError, ConnectionResetError):
                pass

        def do_GET(self):
            parsed = urllib.parse.urlsplit(self.path)
            index = int(urllib.parse.parse_qs(parsed.query)["id"][0])
            value = encode(upstream_parts(flights[index])[parsed.path[1:]])
            time.sleep(PROTOCOL["upstreamDelaySeconds"])
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(value)))
            self.end_headers()
            self.wfile.write(value)

        def log_message(self, *_args):
            pass

    class Upstream(http.server.ThreadingHTTPServer):
        request_queue_size = 128

    server = Upstream((HOST, 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def received(connection, request):
    started = time.perf_counter()
    headers = {"Content-Type": "application/json"} if request.body is not None else {}
    connection.request(request.method, request.path, body=request.body, headers=headers)
    response = connection.getresponse()
    body = response.read()
    return (time.perf_counter() - started) * 1000, response.status, body


def validate(request, result):
    _, status, body = result
    observed = hashlib.sha256(body).hexdigest()
    if status != request.status or observed != request.response_sha256:
        return {"httpStatus": status, "expectedStatus": request.status,
                "expectedBodySha256": request.response_sha256, "observedBodySha256": observed,
                "response": body[:600].decode(errors="replace"), "path": request.path}
    return None


def wave(port, jobs, clients, connect=http.client.HTTPConnection, receive=received):
    def lane(requests):
        connection = connect(HOST, port, timeout=PROTOCOL["requestTimeoutSeconds"])
        try:
            return [(request, receive(connection, request)) for request in requests]
        finally:
            connection.close()

    start = time.perf_counter()
    if clients == 1:
        results = lane(jobs)
    else:
        with concurrent.futures.ThreadPoolExecutor(max_workers=clients) as pool:
            results = [item for lane_results in pool.map(lane, (jobs[i::clients] for i in range(clients)))
                       for item in lane_results]
    elapsed = (time.perf_counter() - start) * 1000
    error = next((error for request, result in results if (error := validate(request, result))), None)
    if error:
        return {"status": "wrong-result", "error": error}
    latencies = sorted(result[0] for _, result in results)
    return {"status": "ok", "elapsedMs": elapsed, "requests": len(latencies),
            "rps": len(latencies) * 1000 / elapsed, "p50Ms": statistics.median(latencies),
            "p95Ms": latencies[(95 * len(latencies) + 99) // 100 - 1],
            "latenciesMs": latencies}


def job_list(spec, requests, count, offset=0):
    kinds = spec["requests"] if "requests" in spec else [spec.get("request", spec["id"])]
    return [requests[kinds[i % len(kinds)]][(i // len(kinds)) % 20]
            for i in range(offset, offset + count)]


def network_error(error):
    return {"status": "timeout" if isinstance(error, TimeoutError) else "error",
            "error": str(error)}


def http_trial(command, cwd, requests, spec, measurement, *, connect=http.client.HTTPConnection,
               receive=received, cpu_time=None, rss_bytes=None, run_wave=wave):
    with tempfile.TemporaryFile() as stderr, tempfile.TemporaryFile() as stdout:
        started = time.perf_counter()
        child = subprocess.Popen(["/usr/bin/time", "-l", *command], cwd=cwd, env=ENV,
                                 start_new_session=True, stdout=stdout, stderr=stderr)
        port = server_pid = None
        row = {"startup": {"status": "timeout"}}
        try:
            while time.perf_counter() - started < PROTOCOL["startupTimeoutSeconds"]:
                # pread leaves the server's inherited output cursor alone.
                line = next((line for line in os.pread(stdout.fileno(), 100_000, 0).splitlines()
                             if line.startswith(b"READY ")), None)
                if line:
                    fields = line.split()
                    if len(fields) == 3:
                        port, server_pid = map(int, fields[1:])
                        row["startup"] = {"status": "listening",
                                          "listenMs": (time.perf_counter() - started) * 1000}
                        break
                if child.poll() is not None:
                    row["startup"]["status"] = "error"
                    break
                time.sleep(0.002)

            if port is not None:
                cold_route = (spec or {}).get("coldRequest", PROTOCOL["coldRequest"])
                first = requests[cold_route][0]
                connection = connect(HOST, port, timeout=PROTOCOL["requestTimeoutSeconds"])
                try:
                    result = receive(connection, first)
                    complete = (time.perf_counter() - started) * 1000
                    error = validate(first, result)
                    row["startup"].update(status="wrong-result" if error else "ok",
                                          firstResponseMs=complete, firstRequestMs=result[0])
                    if error:
                        row["startup"]["error"] = error
                except (OSError, http.client.HTTPException) as error:
                    row["startup"].update(network_error(error))
                finally:
                    connection.close()

                if spec is not None:
                    try:
                        warmup = spec["warmup"] if measurement else len(spec.get("requests", [None]))
                        warm = run_wave(port, job_list(spec, requests, warmup), spec["clients"] if measurement else 1, connect, receive)
                        start_rss = rss_bytes(server_pid) if measurement and rss_bytes else None
                        before = cpu_time(server_pid) if measurement and cpu_time else None
                        result = (run_wave(port, job_list(spec, requests, spec["count"], warmup), spec["clients"], connect, receive)
                                  if measurement and warm["status"] == "ok" else warm)
                        if before is not None and result["status"] == "ok":
                            result["warmCpuUs"] = (cpu_time(server_pid) - before) * 1e6 / result["requests"]
                        if start_rss is not None and result["status"] == "ok":
                            end_rss = rss_bytes(server_pid)
                            result.update(warmStartRssBytes=start_rss, warmEndRssBytes=end_rss,
                                          rssChangeBytesPerRequest=(end_rss - start_rss) / result["requests"])
                    except (OSError, http.client.HTTPException) as error:
                        result = network_error(error)
                    row["result"] = result
        finally:
            if child.poll() is None:
                try:
                    if server_pid is not None:
                        os.kill(server_pid, signal.SIGTERM)
                    else:
                        os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            try:
                child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
        stderr.seek(0)
        details = stderr.read().decode(errors="replace")
        stdout.seek(0)
        row["stdout"] = stdout.read(10000).decode(errors="replace").strip()
        row["stderr"] = details[:6000]
        row["exit"] = child.returncode
        if row["startup"]["status"] == "error" and any(message in details for message in (
                "No such built-in module: node:http2", "Cannot find module 'http2'",
                "Cannot find package 'http2'")):
            row["startup"]["status"] = "unsupported"
        row.update(process_stats(details))
        row.setdefault("result", row["startup"])
        if (measurement and spec is not None and row["startup"]["status"] == "ok"
                and row["result"]["status"] == "ok" and "processUserCpuMs" in row):
            serviced = 1 + spec["warmup"] + row["result"]["requests"]
            cpu = row["processUserCpuMs"] + row["processSysCpuMs"]
            row["result"]["cpuUsPerRequest"] = cpu * 1000 / serviced
            if "instructions" in row:
                row["result"]["instructionsPerRequest"] = row["instructions"] / serviced
        return row


def portable_scripts(work, esbuild, flights, portable):
    scripts = {}
    for name in MANIFEST["portable"]:
        for phase, warm, count in (("cold", 0, 1), ("warm", PROTOCOL["portableWarmup"],
                                                 PROTOCOL["portableCount"])):
            key = name + "." + phase
            invoke = ("app.search(inputs[i % inputs.length])" if name == "search"
                      else "app.batch(JSON.parse(inputs[i % inputs.length]))")
            script = f"""
const {{ build }} = require("./application.mjs");
const write = typeof print === "function" ? print : line => console.log(line);
const app = build(JSON.parse({json.dumps(encode(flights).decode())}));
const inputs = {encode(portable[name]).decode()};
const outputs = [];
for (let i = 0; i < {warm}; i++) {invoke};
const started = performance.now();
for (let i = {warm}; i < {warm + count}; i++) outputs.push({invoke});
const workMs = performance.now() - started;
write("BENCH " + JSON.stringify({{outputs, workMs, count: {count}}}));
"""
            path = work / (key + ".cjs")
            bundled = subprocess.run([esbuild, "--bundle", "--format=iife", "--platform=browser",
                                      "--target=es2022", "--sourcefile=bench.cjs", "--log-level=error"],
                                     cwd=work, input=script, text=True, capture_output=True, check=True)
            path.write_text(bundled.stdout)
            scripts[key] = path
    return scripts


def portable_trial(command, oracle, name, phase):
    with tempfile.TemporaryFile() as stderr, selectors.DefaultSelector() as selector:
        started = time.perf_counter()
        deadline = started + PROTOCOL["startupTimeoutSeconds"]
        ready = None
        output = bytearray()
        with subprocess.Popen(["/usr/bin/time", "-l", *command], env=ENV, stdout=subprocess.PIPE,
                              stderr=stderr, start_new_session=True) as child:
            selector.register(child.stdout, selectors.EVENT_READ)
            timed_out = False
            try:
                while True:
                    remaining = deadline - time.perf_counter()
                    if remaining <= 0 or not selector.select(remaining):
                        raise subprocess.TimeoutExpired(command, PROTOCOL["startupTimeoutSeconds"])
                    chunk = os.read(child.stdout.fileno(), 65536)
                    if not chunk:
                        break
                    output.extend(chunk)
                    if ready is None and any(line.startswith(b"BENCH ") for line in output.split(b"\n")[:-1]):
                        ready = (time.perf_counter() - started) * 1000
                child.wait(timeout=max(0, deadline - time.perf_counter()))
            except subprocess.TimeoutExpired:
                timed_out = True
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
            exit_code = child.returncode
        stderr.seek(0)
        details = stderr.read().decode(errors="replace")
    lines = output.decode(errors="replace").splitlines()
    payloads = [line[6:] for line in lines if line.startswith("BENCH ")]
    row = {"exit": exit_code, "readyMs": ready, "stderr": details[:6000], **process_stats(details)}
    if timed_out:
        row["status"] = "timeout"
    elif len(payloads) == 1 and ready is not None:
        payload = json.loads(payloads[0])
        outputs = payload.pop("outputs")
        row["observed"] = [digest(200, result) if name == "search" else
                           digest(result["status"], result["body"]) for result in outputs]
        expected = [oracle[i % len(oracle)].expected for i in range(
            PROTOCOL["portableWarmup"] if phase == "warm" else 0,
            PROTOCOL["portableWarmup"] + PROTOCOL["portableCount"] if phase == "warm" else 1)]
        row["status"] = "ok" if row["observed"] == expected and row["exit"] == 0 else "wrong-result"
        if row["status"] == "ok":
            row["ms"] = payload["workMs"] / payload["count"] if phase == "warm" else ready
    else:
        row["status"] = "error"
    return row


def rotate(engines, index, reverse):
    index %= len(engines)
    order = engines[index:] + engines[:index]
    return order[::-1] if reverse else order


def near(values):
    ordered = sorted(value for value in values if value)
    return any(rhs / lhs <= PROTOCOL["closeRatio"] for lhs, rhs in zip(ordered, ordered[1:]))


def main(args):
    args.work = args.work.resolve()
    args.out = args.out.resolve()
    args.out.mkdir(parents=True, exist_ok=True)
    if not args.smoke and (args.out / "raw.jsonl").exists():
        raise SystemExit("Use a fresh output directory")
    if sha(args.input) != MANIFEST["input"]["sha256"]:
        raise SystemExit("Public input checksum differs")
    flights = json.loads(args.input.read_bytes())
    local_input = args.work / "flights-10k.json"
    shutil.copyfile(args.input, local_input)
    for name in ("server.cjs", "server.mjs", "server-core.mjs", "application.mjs"):
        shutil.copyfile(HERE / name, args.work / name)
    if sha(HERE / "package-lock.json") != sha(args.work / "package-lock.json"):
        raise SystemExit("Installed dependency manifest differs")
    for name in ("application", "server-core"):
        subprocess.run([args.esbuild, f"{name}.mjs", "--platform=node", "--format=cjs",
                        "--target=es2022", f"--outfile={name}.cjs", "--log-level=error"],
                       cwd=args.work, check=True)
    requests, portable = fixtures(flights)
    scripts = {} if args.smoke or args.post else portable_scripts(args.work, args.esbuild, flights, portable)
    node = capture(shutil.which("fnm"), "exec", "--using=" + args.node, "node", "-p", "process.execPath")

    def otter(binary):
        return [str(binary.resolve()), "--timeout", "0", f"--allow-net={HOST}",
                f"--allow-read={args.work}"]

    commands = {"otter": otter(args.otter), "node26": [node], "bun": [shutil.which("bun")],
                "jsc": [str(JSC)]}
    http_engines = HTTP_ENGINES
    portable_engines = PORTABLE_ENGINES
    if args.before is not None:
        commands["before"] = otter(args.before)
        http_engines = (*http_engines, "before")
        portable_engines = (*portable_engines, "before")
    if not args.smoke:
        lock = {
            "manifest": MANIFEST,
            "sha256": {name: sha(HERE / name) for name in
                       ("manifest.json", "run.py", "server.cjs", "server.mjs", "server-core.mjs",
                        "application.mjs", "package-lock.json")},
            "scripts": {key: sha(path) for key, path in scripts.items()},
            "generatedModules": {name: sha(args.work / name) for name in ("application.cjs", "server-core.cjs")},
            "oracle": {name: [{"method": item.method, "path": item.path,
                               "bodySha256": hashlib.sha256(item.body).hexdigest() if item.body else None,
                               "responseSha256": item.response_sha256, "expectedStatus": item.status,
                               "canonicalStatusBodySha256": item.expected} for item in values]
                       for name, values in requests.items()},
        }
        (args.out / "lock.json").write_text(json.dumps(lock, indent=2) + "\n")
        runtime = environment(args, commands)
        (args.out / "environment.json").write_text(json.dumps(runtime, indent=2) + "\n")
        versions = runtime["versions"]
        print(f'{versions["otter"]} / JSC {versions["jsc"]} / Node {versions["node26"]["node"]} / '
              f'Bun {versions["bun"]}; {runtime["host"][-1]}', flush=True)

    results = []

    def save(row):
        results.append(row)
        if not args.smoke:
            with (args.out / "raw.jsonl").open("a") as stream:
                stream.write(json.dumps(row, separators=(",", ":")) + "\n")
        if args.verbose or args.smoke:
            status = row["status"] if "status" in row else row["result"]["status"]
            print(row["track"], row["case"], row.get("scenario", ""), row["round"],
                  row["engine"], status, file=sys.stderr, flush=True)

    upstream = upstream_server(flights)
    try:
        def schedules(round_number, reverse, frameworks, portable_cases):
            for index, (name, scenario) in enumerate(frameworks):
                framework, module = name.split(".")
                entry = "server.cjs" if module == "cjs" else "server.mjs"
                spec = http_cases[scenario]
                order = rotate(http_engines, index + round_number, reverse)
                for engine in order:
                    command = [*commands[engine], str(args.work / entry), framework,
                               str(local_input), str(upstream.server_port)]
                    row = http_trial(command, args.work, requests, spec, not args.smoke)
                    save(dict(row, track="http", case=name, round=round_number,
                              engine=engine, order=order, scenario=scenario))
            for index, key in enumerate(portable_cases):
                name, phase = key.split(".")
                order = rotate(portable_engines, index + round_number, reverse)
                for engine in order:
                    row = portable_trial([*commands[engine], str(scripts[key])], requests[name], name, phase)
                    save(dict(row, track="portable", case=key, round=round_number, engine=engine, order=order))

        http_cases = {"cold": None, **{spec["id"]: spec for spec in MANIFEST["http"]}}
        frameworks = [(framework + "." + module, scenario) for framework in MANIFEST["frameworks"]
                      for module in MANIFEST["moduleSystems"] for scenario in http_cases]
        if args.post:
            post = MANIFEST["post"]
            frameworks = [tuple(case) for case in post["cases"]]
            params = {key: post[key] for key in ("count", "warmup", "clients")}
            for scenario in ("batch", "invalid"):
                http_cases[scenario] = {**http_cases[scenario], **params}
        for index in range(1 if args.smoke else PROTOCOL["rounds"]):
            schedules(index + 1, False, frameworks, scripts)
        if args.smoke:
            print("Checked each request kind in every HTTP scenario. Smoke timings are not reported.")
            for row in results:
                if row["result"]["status"] != "ok":
                    print(row["case"], row["scenario"], row["engine"], row["result"]["status"],
                          row["result"].get("error") or row["stderr"].splitlines()[0:3])
            return

        def values(track, case, engine, selector):
            return [value for row in results if (row["track"], row["case"], row["engine"]) ==
                    (track, case, engine) and (value := selector(row)) is not None]

        def medians(track, case, engines, selector):
            return [statistics.median(sample) for engine in engines
                    if (sample := values(track, case, engine, selector))]

        def http_select(key):
            return lambda row: (row["startup"].get("firstResponseMs") if key == "cold"
                                and row["startup"]["status"] == "ok"
                                else row["result"].get("rps")) if row["scenario"] == key else None

        close_http = [(name, scenario) for name, scenario in frameworks if args.post or
                      near(medians("http", name, http_engines, http_select(scenario)))]
        close_portable = [name for name in scripts if near(
            medians("portable", name, portable_engines, lambda row: row.get("ms")))]
        for index in range(PROTOCOL["reverseRounds"]):
            schedules(PROTOCOL["rounds"] + index + 1, True, close_http, close_portable)
        display(results, PROTOCOL["rounds"])
    finally:
        upstream.shutdown()
        upstream.server_close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--otter", required=True, type=Path)
    parser.add_argument("--before", type=Path, help="earlier Otter build to interleave")
    parser.add_argument("--otter-rev", required=True)
    parser.add_argument("--work", required=True, type=Path, help="npm ci directory with the pinned lock")
    parser.add_argument("--input", required=True, type=Path)
    parser.add_argument("--esbuild", type=Path)
    parser.add_argument("--node", default="26.14.0")
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--post", action="store_true", help="run the longer HTTP POST scenarios")
    parser.add_argument("--verbose", action="store_true")
    args = parser.parse_args()
    args.esbuild = (args.esbuild or args.work / "node_modules" / ".bin" / "esbuild").resolve()
    with tempfile.TemporaryDirectory(prefix="otter-web-results-") as scratch:
        args.out = Path(scratch)
        main(args)
