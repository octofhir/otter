#!/usr/bin/env python3
"""Prepare common JS entry points and record exact input and script hashes."""
import argparse
import hashlib
import json
import subprocess
import tarfile
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
HEAD = "dd781235d2eaad0c4b68f30d65566d77fc5de8cb"
WEB = "4a12828c6a1eed02a70c011bd080445dd319a05f"
OCTANE = "570ad1ccfe86e3eecba0636c8f932ac08edec517"
VEGA = "192178cf90a83fedccbab80c1f067c29cac6a697"
SUITE = json.loads((HERE / "suite.json").read_text())


def sha(data):
    return hashlib.sha256(data).hexdigest()


def git_file(tree, ref, name):
    return subprocess.check_output(["git", "-C", tree, "show", f"{ref}:{name}"])


def js(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def browser_bundle(cache, package):
    entry = f"import * as library from {js(package)}; export {{ library as default }};"
    bundled = subprocess.check_output([
        str(cache / "node_modules" / ".bin/esbuild"), "--bundle", "--platform=browser", "--format=iife",
        "--target=es2022", "--global-name=benchBundle", "--legal-comments=inline",
        "--sourcefile=library.js", "--log-level=error",
    ], cwd=cache, input=entry, text=True)
    return bundled + "\nvar benchLib = benchBundle.default;"


def fixed_input_source(case, library, source, cold=False):
    spec = js(dict(id=case.get("workload", case["id"]), warmup=0 if cold else case["warmup"],
                   count=1 if cold else case["throughputCount"]))
    return "\n;\n".join((
        (HERE / "clock.js").read_text(), library, "const benchInput = " + js(source),
        "const benchSpec = " + spec, (HERE / "workloads.js").read_text(),
        (HERE / "fingerprint.js").read_text(),
        (HERE / ("measure.js" if cold else "throughput.js")).read_text(),
    ))


def prepare(cache, generated, lock_path):
    generated.mkdir(parents=True, exist_ok=True)
    inputs = {}
    bundles = {}
    scripts = {}
    nm = cache / "node_modules"
    lib = nm / "typescript/lib"
    project = generated / "project"
    public = {
        f"{pkg}-{version}.tgz": f"https://registry.npmjs.org/{pkg}/-/{pkg}-{version}.tgz"
        for pkg, version in (
            ("zod", "3.25.76"), ("bootstrap", "4.0.0-beta.3"), ("bootstrap-icons", "1.13.1")
        )
    }
    public.update({
        name: f"https://raw.githubusercontent.com/vega/vega-datasets/{VEGA}/data/{name}"
        for name in ("seattle-weather.csv", "us-10m.json", "movies.json", "flights-2k.json", "flights-10k.json")
    })

    def remember(name, data):
        inputs[name] = sha(data)
        return data.decode("utf-8")

    def fetch(name):
        dest = cache / name
        if not dest.is_file():
            with urllib.request.urlopen(public[name], timeout=30) as response:
                dest.write_bytes(response.read())
        return dest

    def repo(name):
        return remember(f"otter@{HEAD}/{name}", git_file(ROOT, HEAD, name))

    def suite_file(suite, ref, name):
        tree = ROOT / "benchmarks/.suite-cache" / suite
        return remember(f"{suite}@{ref}/{name}", git_file(tree, ref, name))

    def web(name):
        return suite_file("web-tooling-benchmark", WEB, "third_party/" + name)

    def octane(name):
        return suite_file("octane", OCTANE, name)

    def tar_text(archive, name):
        with tarfile.open(fetch(archive)) as tar:
            return remember(f"{public[archive]}#{name}", tar.extractfile(name).read())

    bootstrap = web("bootstrap-4.0.0.css")
    data = {
        "acorn-jquery": web("jquery-3.2.1.js"),
        "terser-backbone": web("backbone-1.1.0.js"),
        "marked-handbook": [
            repo("docs/site/src/content/docs/" + name) for name in (
                "engine/architecture.md", "engine/frontend.md", "engine/gc-api.md",
                "engine/native-call-abi.md", "extensions/embedding-extensions.md",
                "extensions/js-surface-builders.md", "extensions/handle-scopes.md",
            )
        ],
        "xml-icons": tar_text("bootstrap-icons-1.13.1.tgz", "package/bootstrap-icons.svg"),
        "diff-bootstrap": [tar_text("bootstrap-4.0.0-beta.3.tgz", "package/dist/css/bootstrap.css"), bootstrap],
        "css-live": [bootstrap, web("angular-material-1.1.8.css"), web("foundation-6.4.2.css")],
        "maps-live": [
            web(name) for name in (
                "lodash.min-4.17.4.js.map", "preact-8.2.5.js.map",
                "source-map.min-0.5.7.js.map", "underscore.min-1.8.3.js.map",
            )
        ],
    }
    for case, name in (
        ("csv-weather", "seattle-weather.csv"), ("geo-counties", "us-10m.json"),
        ("pako-movies", "movies.json"),
    ):
        data[case] = remember(public[name], fetch(name).read_bytes())
    data["json-live"] = [
        remember(public[name], fetch(name).read_bytes()) for name in ("flights-10k.json", "flights-2k.json")
    ]

    config = {
        "compilerOptions": {
            "target": "ES2020", "module": "CommonJS", "strict": True, "skipLibCheck": True,
            "declaration": True, "newLine": "lf", "lib": ["ES2020", "DOM"],
            "types": [], "rootDir": "./src", "outDir": "./out",
        },
        "files": ["./src/index.ts"],
    }
    zod = "zod-3.25.76.tgz"
    source = {}
    prefix = "package/src/v3/"
    with tarfile.open(fetch(zod)) as tar:
        for name in sorted(tar.getnames()):
            if not name.startswith(prefix) or not name.endswith(".ts"):
                continue
            local = name.removeprefix(prefix)
            if local.startswith(("tests/", "benchmarks/")):
                continue
            rel = "src/" + local
            source["/" + rel] = remember(f"{public[zod]}#{name}", tar.extractfile(name).read())
            (project / rel).parent.mkdir(parents=True, exist_ok=True)
            (project / rel).write_text(source["/" + rel], encoding="utf-8")
    (project / "tsconfig.json").write_text(js(config) + "\n", encoding="utf-8")
    inputs["generated/project/tsconfig.json"] = sha((project / "tsconfig.json").read_bytes())

    # preProcessFile handles TypeScript's library directives using its scanner.
    declarations = subprocess.check_output([
        "node", "-e", """
        const fs = require('node:fs');
        const path = require('node:path');
        const ts = require(process.argv[1]);
        const pending = ['lib.es2020.d.ts', 'lib.dom.d.ts'];
        const seen = new Set();
        for (const name of pending) {
          if (seen.has(name)) continue;
          seen.add(name);
          const content = fs.readFileSync(path.join(process.argv[2], name), 'utf8');
          for (const ref of ts.preProcessFile(content).libReferenceDirectives)
            pending.push('lib.' + ref.fileName + '.d.ts');
        }
        console.log(JSON.stringify([...seen].sort()));
        """, str(lib / "typescript.js"), str(lib),
    ], text=True)
    for name in json.loads(declarations):
        source["/lib/" + name] = remember("typescript@5.9.3/lib/" + name, (lib / name).read_bytes())
    data["ts-zod"] = dict(config=config, **source)
    # Record both files behind the real tsc CLI.
    for name in ("tsc.js", "_tsc.js"):
        remember("typescript@5.9.3/lib/" + name, (lib / name).read_bytes())

    clock = (HERE / "clock.js").read_text()
    workloads = (HERE / "workloads.js").read_text()
    fingerprint = (HERE / "fingerprint.js").read_text()
    measure = fingerprint + "\n" + (HERE / "measure.js").read_text()

    def write(name, *parts):
        target = generated / (name + ".cjs")
        target.write_text("\n;\n".join(parts), encoding="utf-8")
        scripts[name] = sha(target.read_bytes())

    def bundle(package):
        if not package:
            return ""
        if package == "typescript":
            code = remember("typescript@5.9.3/lib/typescript.js", (lib / "typescript.js").read_bytes())
            output = f"var benchLib = (function(module, require) {{\n{code}\nreturn ts;\n}})();"
        else:
            output = browser_bundle(cache, package)
            if package == "pako":
                # System JSC has neither Web API. All engines must run Pako's own UTF-8 codec.
                output = "var TextEncoder = undefined, TextDecoder = undefined;\n" + output
        bundles[package] = sha(output.encode())
        return output

    for case in SUITE["main"]:
        name = case["id"]
        library = bundle(case.get("package"))
        for mode, warmup, count in (
            ("cold", 0, 1), ("warm", case["warmup"], case["count"]),
        ):
            spec = js(dict(id=name, warmup=warmup, count=count))
            write(f"{name}.{mode}", clock, library, "const benchInput = " + js(data[name]),
                  "const benchSpec = " + spec, workloads, measure)
        if "throughputCount" in case:
            write(f"{name}.throughput", fixed_input_source(case, library, data[name]))
        if name == "json-live":
            write("json-live.oracle", clock, library, "const benchInput = " + js(data[name]),
                  'const benchSpec = {id:"json-live",warmup:0,count:2}', workloads, measure)

    control_clock = """
      if (typeof console === "undefined") globalThis.console = {log: print};
      const controlNow = () => globalThis.performance.now();
    """
    for mode, warmup, count in (("cold", 0, 1), ("warm", 64, 96)):
        pdf_driver = f"""(() => {{
          const started = controlNow();
          setupPdfJS();
          const prepared = controlNow();
          for (let i = 0; i < {warmup}; i++) runPdfJS();
          const start = controlNow();
          for (let i = 0; i < {count}; i++) runPdfJS();
          const elapsed = controlNow() - start;
          if (canvas_logs.length !== {warmup + count}) throw Error("render count");
          const sample = JSON.stringify(canvas_logs[canvas_logs.length - 1]);
          let hash = 2166136261;
          for (let i = 0; i < sample.length; i++) hash = Math.imul(hash ^ sample.charCodeAt(i), 16777619);
          tearDownPdfJS();
          console.log("BENCH " + JSON.stringify({{
            hashes: [sample.length + ":" + (hash >>> 0).toString(16)],
            setupMs: prepared - started, workMs: elapsed, count: {count},
          }}));
        }})();
        """
        write(f"octane-pdfjs.{mode}", control_clock, octane("base.js"), octane("pdfjs.js"), pdf_driver)

    write("octane-typescript.cold", control_clock, octane("base.js"), octane("typescript.js"),
          octane("typescript-input.js"), octane("typescript-compiler.js"), """
          setupTypescript();
          for (let i = 0; i < 8; i++) runTypescript();
          console.log("BENCH " + JSON.stringify({hashes: ["" + parseErrors.length, "" + outfile.cumulative_checksum]}));
          tearDownTypescript();
    """)
    for name, result in (("regexp", "octane-block-checksums"), ("zlib", "zlib-ok:720:72000000:2773014")):
        write(f"fixed-{name}.cold", control_clock, repo(f"benchmarks/fixtures/fixed-work/{name}.js"),
              f"console.log('BENCH ' + JSON.stringify({{hashes: [{js(result)}]}}));")
    write("global-shell", """
        const fs = require("node:fs");
        const vm = require("node:vm");
        const file = process.argv[2];
        vm.runInThisContext(fs.readFileSync(file, "utf8"), {filename: file});
    """)

    for name in ("suite.json", "clock.js", "measure.js", "fingerprint.js", "throughput.js", "workloads.js", "package-lock.json", "prepare.py"):
        inputs[f"harness/{name}"] = sha((HERE / name).read_bytes())
    for name in public:
        inputs[public[name]] = sha(fetch(name).read_bytes())
    lock = dict(inputs=inputs, bundles=bundles, scripts=scripts, protocol=SUITE)
    if lock_path.exists() and json.loads(lock_path.read_text()) != lock:
        raise SystemExit(f"Generated inputs differ from {lock_path}")
    lock_path.write_text(json.dumps(lock, indent=2, sort_keys=True) + "\n", encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cache", type=Path)
    parser.add_argument("generated", type=Path)
    parser.add_argument("lock", type=Path)
    selected = parser.add_mutually_exclusive_group()
    selected.add_argument("--acorn-input", type=Path, help="Parse a JavaScript source file with Acorn")
    selected.add_argument("--pako-input", type=Path, help="Compress a UTF-8 file with the runtime Web codecs")
    selected.add_argument("--semver-lock", type=Path, help="Resolve npm ranges using semver from the cache")
    selected.add_argument("--pako-js-input", type=Path, help="Compress UTF-8 with Pako’s internal codecs on every engine")
    selected.add_argument("--json-response", type=Path, help="Serialize pages of records from a JSON array")
    selected.add_argument("--json-messages", type=Path,
                          help="Serialize paginated key/message records from a diagnostic catalog")
    parser.add_argument("--iterations", type=int, help="Measured iterations of a fixed-input throughput run")
    args = parser.parse_args()
    fixed = next(((name, path) for name, path in (
        ("acorn-jquery", args.acorn_input), ("pako-web", args.pako_input),
        ("pako-portable", args.pako_js_input), ("semver-lock", args.semver_lock),
        ("json-response", args.json_response), ("json-response", args.json_messages),
    ) if path is not None), None)
    if args.iterations is not None and (args.iterations < 1 or fixed is None):
        parser.error("--iterations requires a fixed input and a positive count")
    if fixed:
        name, path = fixed
        case = next(c for c in SUITE["main"] + SUITE["focused"] if c["id"] == name)
        if args.iterations is not None:
            case = dict(case, throughputCount=args.iterations)
        source = path.read_bytes()
        package = case.get("package")
        library = browser_bundle(args.cache.resolve(), package) if package else "var benchLib;"
        if name == "pako-portable":
            library = "var TextEncoder = undefined, TextDecoder = undefined;\n" + library
        if name == "pako-web":
            library += "\nif (typeof TextEncoder !== 'function' || typeof TextDecoder !== 'function') throw Error('Web text codecs unavailable');"
        input_text = source.decode("utf-8")
        if args.json_messages is not None:
            messages = json.loads(input_text)
            if not isinstance(messages, dict) or not all(isinstance(v, str) for v in messages.values()):
                parser.error("--json-messages expects a JSON object with string values")
            input_text = json.dumps([{"key": k, "message": v} for k, v in messages.items()],
                                    ensure_ascii=False, separators=(",", ":"))
        scripts = {
            f"{name}.{mode}.cjs": fixed_input_source(case, library, input_text, cold).encode()
            for mode, cold in (("throughput", False), ("cold", True))
        }
        lock = dict(source=sha(source), **({package + "Bundle": sha(library.encode())} if package else {}),
                    scripts={name: sha(data) for name, data in scripts.items()})
        if args.lock.exists() and json.loads(args.lock.read_text()) != lock:
            parser.error(f"input hashes differ from {args.lock}")
        args.generated.mkdir(parents=True, exist_ok=True)
        for name, data in scripts.items():
            (args.generated / name).write_bytes(data)
        args.lock.write_text(json.dumps(lock, indent=2) + "\n")
    else:
        prepare(args.cache.resolve(), args.generated.resolve(), args.lock)
