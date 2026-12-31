"""Sample a flight API server on macOS while verifying each response."""
import argparse
import json
import os
import signal
import subprocess
import time
from pathlib import Path

import run as web


def profile(args):
    if web.sha(args.input) != web.MANIFEST["input"]["sha256"]:
        raise ValueError(f"Unexpected flights input: {args.input}")
    flights = json.loads(args.input.read_text())
    requests, _ = web.fixtures(flights)
    args.out.mkdir(parents=True, exist_ok=False)
    trace = args.out / "cpu.trace"
    stdout = args.out / "stdout"
    upstream = web.upstream_server(flights)
    try:
        command = [str(args.otter), "--timeout", "0", "--allow-net=127.0.0.1", "run",
                   str(args.work / f"cycle-server.{args.module}"), args.framework, "h1", str(upstream.server_port)]
        recording = ["xcrun", "xctrace", "record", "--template", "Time Profiler", "--no-prompt",
                     "--time-limit", "90s", "--output", str(trace), "--target-stdout", str(stdout),
                     "--launch", "--", *command]
        with (args.out / "record.log").open("w") as log, subprocess.Popen(recording, stdout=log, stderr=log) as child:
            pid = None
            try:
                deadline = time.monotonic() + 45
                while child.poll() is None and time.monotonic() < deadline:
                    ready = stdout.read_text().splitlines() if stdout.exists() else []
                    fields = next((line.split() for line in ready if line.startswith("READY ")), [])
                    if len(fields) == 3:
                        port, pid = map(int, fields[1:])
                        break
                    time.sleep(0.05)
                if pid is None:
                    raise RuntimeError(f"Server did not report READY, see {log.name}")
                jobs = web.job_list({"id": args.route}, requests, args.count)
                result = web.wave(port, jobs, 1)
                (args.out / "requests.json").write_text(json.dumps(dict(command=command, result=result)))
                if result["status"] != "ok":
                    raise RuntimeError(f"Profile workload failed: {result}")
            finally:
                if pid and child.poll() is None:
                    try:
                        os.kill(pid, signal.SIGTERM)
                    except ProcessLookupError:
                        pass
                # Instruments may keep recording after the tracee exits. End
                # the recording and let it finish writing the trace bundle.
                if child.poll() is None:
                    child.send_signal(signal.SIGINT)
                child.wait()
    finally:
        upstream.shutdown()
        upstream.server_close()
    subprocess.run(["xcrun", "xctrace", "export", "--input", str(trace), "--xpath",
                    '/trace-toc/run/data/table[@schema="time-profile"]',
                    "--output", str(args.out / "cpu.xml")], check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("otter", "input", "work", "out"):
        parser.add_argument("--" + name, type=lambda s: Path(s).resolve(), required=True)
    parser.add_argument("--framework", choices=("hono", "fastify"), required=True)
    parser.add_argument("--module", choices=("mjs", "cjs"), default="cjs")
    parser.add_argument("--route", choices=("lookup", "batch", "fanout"), required=True)
    parser.add_argument("--count", type=int, default=10000)
    profile(parser.parse_args())
