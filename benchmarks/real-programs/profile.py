#!/usr/bin/env python3
"""Capture same-process AArch64 Otter maps and summarize Instruments samples."""
import argparse
import bisect
import collections
import json
import shutil
import subprocess
import xml.etree.ElementTree as ET
from pathlib import Path

from run import ENV


def locations(bundle):
    objects = []
    for maps in bundle.glob("*/code-map.json"):
        data = json.loads(maps.read_text())
        span = data["runtimeAddressRange"]
        manifest = json.loads((maps.parent / "manifest.json").read_text())
        regions = sorted((r for r in data["regions"] if r["endOffset"] > r["startOffset"]),
                         key=lambda r: (r["startOffset"], r["endOffset"]))
        objects.append((int(span["start"], 16), int(span["endExclusive"], 16), maps.parent,
                        manifest, regions, [r["startOffset"] for r in regions],
                        (maps.parent / "code.bin").read_bytes()))
    objects.sort()
    limits = [obj[0] for obj in objects]

    def locate(frame, caller=False):
        address = frame.get("addr")
        if address is None:
            return None
        # Instruments may tag low bits for symbolization. AArch64 instructions are aligned.
        pc = (int(address, 16) & ~3) - 4 * caller
        idx = bisect.bisect_right(limits, pc) - 1
        if idx < 0:
            return None
        start, end, path, manifest, regions, offsets, code = objects[idx]
        if pc >= end:
            return None
        offset = pc - start
        if caller:
            # A sampled stack frame is only evidence of a JIT call if its
            # return address follows a BL or BLR in this installed code object.
            if offset + 4 > len(code):
                return None
            word = int.from_bytes(code[offset:offset + 4], "little")
            if word & 0xFC000000 != 0x94000000 and word & 0xFFFFFC1F != 0xD63F0000:
                return None
        region_idx = bisect.bisect_right(offsets, offset)
        region = next((candidate for candidate in reversed(regions[:region_idx])
                       if offset < candidate["endOffset"]), {})
        return path, manifest, region, offset

    return locate


def compile_samples(xml, bundle, retained):
    locate = locations(bundle)
    root = ET.parse(xml).getroot()
    elements = {el.get("id"): el for el in root.iter() if el.get("id")}
    symbols = sorted({name for frame in root.iter("frame")
                      if (name := frame.get("name", "")).startswith(("_R", "_ZN"))})
    decoded = subprocess.check_output(["/usr/bin/xcrun", "llvm-cxxfilt"],
                                      input="\n".join(symbols) + "\n", text=True).splitlines()
    demangled = dict(zip(symbols, decoded))

    def resolve(element):
        if element is not None and element.get("ref"):
            return elements[element.get("ref")]
        return element

    categories = collections.Counter()
    seen_threads = collections.Counter()
    leaves = collections.Counter()
    generated = collections.Counter()
    helper_calls = collections.Counter()
    calls = collections.Counter()
    examples = {}
    offsets = collections.defaultdict(collections.Counter)

    for row in root.iter("row"):
        state = resolve(row.find("thread-state"))
        if state is None or state.text != "Running":
            continue
        thread = resolve(row.find("thread")).get("fmt", "")
        thread_kind = thread.split(" (")[0]
        seen_threads[thread_kind] += 1
        stack = resolve(row.find("tagged-backtrace"))
        if stack is not None:
            stack = resolve(stack.find("backtrace"))
        else:
            stack = resolve(row.find("backtrace"))
        if stack is None:
            continue
        frames = [resolve(frame) for frame in stack.findall("frame")]
        names = [demangled.get(name, name) for frame in frames if (name := frame.get("name"))]
        if not names:
            continue
        joined = " ".join(names)
        leaf = names[0]
        leaves[leaf] += 1
        site = locate(frames[0])
        if any(name in joined for name in ("write_jit_artifacts", "write_jit_debug_report")):
            category = "diagnostic_artifacts"
        elif thread_kind.startswith("otter-jit-compiler"):
            category = "jit_compiler_thread"
        elif "oxc_" in joined or "otter_compiler::" in joined or "otter_bytecode::compiler" in joined:
            category = "js_frontend"
        elif thread_kind.startswith("otter-gc") or any(name in joined for name in (
                                              "scavenge", "MinorCollector", "MajorCollector",
                                              "collect_minor", "collect_major", "mark_from_roots",
                                              "otter_gc::collection", "otter_gc::collect")):
            category = "gc"
        elif site and site[1].get("functionName") == "fingerprint":
            category = "result_validation"
        elif site:
            category = "generated_js"
        elif any(name in leaf for name in ("alloc", "memalign", "reserve_external")):
            category = "allocation_leaf"
        elif thread_kind == "Main Thread" or "startup_image" in leaf or "bootstrap" in leaf:
            category = "host_startup_or_exit"
        elif "otter_vm::" in joined or "otter_gc::" in joined:
            category = "vm_runtime_or_interpreter"
        else:
            category = "other"
        categories[category] += 1

        caller = False
        if not site and category == "vm_runtime_or_interpreter":
            for frame in frames[1:]:
                site = locate(frame, caller=True)
                if site:
                    caller = True
                    break
        if site:
            path, manifest, region, offset = site
            key = (manifest["codeObjectId"], region.get("startOffset", -1))
            examples[key] = (path, manifest, region)
            if caller:
                helper_calls[key, leaf] += 1
                calls[key] += 1
            else:
                generated[key] += 1
            offsets[key, leaf if caller else None][offset] += 1
            offsets[key, "all"][offset] += 1

    def expand(key, n, helper=None, combined=False):
        path, manifest, region = examples[key]
        hot = [dict(offset=f"+0x{off:08x}", n=hits)
               for off, hits in offsets[key, "all" if combined else helper].most_common(5)]
        return dict(samples=n, directory=path.name, tier=manifest["tier"], id=key[0],
                    name=manifest.get("functionName"), bytecodeBytes=manifest["bytecodeBytes"],
                    codeBytes=manifest["codeBytes"], region=region, hotOffsets=hot, helper=helper)

    # Distill each profile to top observations and save its corresponding code artifacts.
    native = [expand(key, n) for key, n in generated.most_common(30)]
    helpers = [expand(key, n, name) for (key, name), n in helper_calls.most_common(20)]
    frequent_calls = [expand(key, n, combined=True) for key, n in calls.most_common(20)]
    retained.mkdir(exist_ok=True, parents=True)
    for directory in sorted({row["directory"] for row in native[:12] + helpers[:8]}):
        dest = retained / directory
        dest.mkdir(exist_ok=True)
        for file in ("manifest.json", "optimized-ir.txt", "code-map.json", "bytecode.txt",
                     "asm.txt", "relocations.json", "template-plan.txt"):
            source = bundle / directory / file
            if source.exists():
                shutil.copyfile(source, dest / file)
    return dict(categories=dict(categories), threads=dict(seen_threads),
                leaves=leaves.most_common(100), generated=native, helpers=helpers, calls=frequent_calls)


def run(otter, script, work, report):
    work.mkdir(exist_ok=True, parents=True)
    report.mkdir(exist_ok=True, parents=True)
    artifacts = work / "artifacts"
    trace = work / "cpu.trace"
    out = work / "target.stdout"
    stdout = (work / "trace.log").open("w")
    command = [str(otter), f"--jit-events={work / 'events.json'}",
               f"--jit-artifacts={artifacts}", "--timeout", "0", "run", str(script)]
    try:
        subprocess.run(["/usr/bin/xcrun", "xctrace", "record", "--template", "Time Profiler",
                        "--no-prompt", "--time-limit", "25s", "--output", str(trace), "--target-stdout", str(out),
                        "--launch", "--", *command],
                       env=ENV, stdout=stdout, stderr=subprocess.STDOUT, check=True, timeout=45)
    finally:
        stdout.close()
    xml = work / "cpu.xml"
    subprocess.run(["/usr/bin/xcrun", "xctrace", "export", "--input", str(trace),
                    "--xpath", '/trace-toc/run/data/table[@schema="time-profile"]', "--output", str(xml)],
                   check=True, env=ENV, timeout=60)
    if not artifacts.exists():
        raise SystemExit("Otter JIT artifacts were not written")
    summary = compile_samples(xml, artifacts, work / "hot-artifacts")
    summary.update(script=script.name, command=command)
    (report / "cpu-samples.json").write_text(json.dumps(summary, indent=2) + "\n")
    for name in ("target.stdout", "trace.log"):
        source = work / name
        if source.exists():
            shutil.copyfile(source, report / name)
    # Separate diagnostic runs keep the Instruments capture and GC telemetry independent.
    diagnostics = dict(ENV, OTTER_CLI_STARTUP_TIMINGS="1", OTTER_STATS="1")
    cold = script.with_name(script.name.replace(".warm.", ".cold."))
    for phase, source in (("cold", cold), ("warm", script)):
        with (report / f"{phase}-diagnostics.stderr").open("w") as gc, (
            report / f"{phase}-diagnostics.stdout"
        ).open("w") as output:
            subprocess.run([otter, "--trace-gc", "run", source], env=diagnostics, stdout=output,
                           stderr=gc, timeout=80, check=True)
    subprocess.run([otter, "run", "--cpu-prof", "--cpu-prof-dir", work,
                    "--cpu-prof-name", "js-stacks", script], env=ENV, stdout=subprocess.DEVNULL,
                   timeout=100, check=True)
    js = json.loads((work / "js-stacks.cpuprofile").read_text())
    hits = collections.Counter(js["samples"])
    by_id = {node["id"]: node["callFrame"] for node in js["nodes"]}
    top = [dict(samples=n, **by_id[node]) for node, n in hits.most_common(30)]
    (report / "js-stack-top.json").write_text(json.dumps(dict(total=len(js["samples"]), top=top), indent=2) + "\n")
    return summary


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("otter", type=Path)
    parser.add_argument("script", type=Path)
    parser.add_argument("work", type=Path)
    parser.add_argument("report", type=Path)
    options = parser.parse_args()
    run(*(path.resolve() for path in (options.otter, options.script, options.work, options.report)))
