#!/usr/bin/env python3
"""Compare HTTP/2 throughput, server CPU, and peak memory on macOS."""
import argparse
import json
import os
import select
import shutil
import signal
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

from run import ENV, capture, process_stats, rotate

HERE = Path(__file__).resolve().parent
ROUNDS = 7
TIMEOUT = 20


def trial(command, node, fixture, framework):
    with tempfile.TemporaryFile() as stderr:
        started = time.perf_counter()
        server = subprocess.Popen(["/usr/bin/time", "-l", *command, str(fixture), "server", framework],
                                  env=ENV, stderr=stderr, stdout=subprocess.PIPE, start_new_session=True)
        pid = None
        try:
            if not select.select([server.stdout], [], [], TIMEOUT)[0]:
                raise RuntimeError("server did not start")
            ready = server.stdout.readline().split()
            if len(ready) != 3 or ready[0] != b"READY":
                raise RuntimeError("server terminated before listening")
            port, pid = map(int, ready[1:])
            startup = (time.perf_counter() - started) * 1000
            result = subprocess.run([node, str(fixture), "client", f"http://127.0.0.1:{port}"],
                                    env=ENV, capture_output=True, text=True, timeout=TIMEOUT)
            if result.returncode:
                raise RuntimeError(result.stderr.strip())
            measurement = json.loads(result.stdout)
        except (ValueError, OSError, RuntimeError, subprocess.TimeoutExpired) as error:
            stderr.seek(0)
            raise RuntimeError(f"{error}\n{stderr.read(2000).decode(errors='replace')}") from error
        finally:
            if server.poll() is None:
                try:
                    if pid is None:
                        os.killpg(server.pid, signal.SIGKILL)
                    else:
                        os.kill(pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
            try:
                server.wait(timeout=3)
            except subprocess.TimeoutExpired:
                os.killpg(server.pid, signal.SIGKILL)
                server.wait()
        stderr.seek(0)
        stats = process_stats(stderr.read().decode(errors="replace"))
    requests = measurement.pop("requests")
    measurement["listenMs"] = startup
    if "processUserCpuMs" in stats:
        measurement["cpuUs"] = (stats["processUserCpuMs"] + stats["processSysCpuMs"]) * 1000 / requests
    if "instructions" in stats:
        measurement["instructions"] = stats["instructions"] / requests
    for key, name in (("footprintBytes", "physicalMiB"), ("rssBytes", "rssMiB")):
        if key in stats:
            measurement[name] = stats[key] / 2**20
    return measurement


def main(args):
    work = args.work.resolve()
    fixture = work / "http2-load.cjs"
    shutil.copyfile(HERE / fixture.name, fixture)
    node = capture(shutil.which("fnm"), "exec", "--using=26.14.0", "node", "-p", "process.execPath")

    def otter(binary):
        return [str(binary.resolve()), "--timeout", "0", "--allow-net=127.0.0.1",
                f"--allow-read={work}"]

    engines = {"otter": otter(args.otter), "node": [node], "bun": [shutil.which("bun")]}
    if args.before is not None:
        engines["before"] = otter(args.before)
    results = {engine: [] for engine in engines}
    for round_index in range(ROUNDS):
        for engine in rotate(tuple(engines), round_index, round_index >= 5):
            try:
                result = trial(engines[engine], node, fixture, args.framework)
            except RuntimeError as error:
                print(engine, round_index + 1, "failed", error)
            else:
                results[engine].append(result)
    print(f"{args.framework}: HTTP/2, 8 concurrent GETs, 2400 measured per round")
    for engine, rows in results.items():
        print(engine, f"{len(rows)}/{ROUNDS}")
        for name in dict.fromkeys(name for row in rows for name in row):
            values = [row[name] for row in rows if name in row]
            print(f"  {name} {statistics.median(values):.2f} [{min(values):.2f}, {max(values):.2f}]")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--otter", type=Path, required=True)
    parser.add_argument("--before", type=Path)
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--framework", choices=("raw", "hono", "fastify"), default="raw")
    main(parser.parse_args())
