"""Run the same embedded GC probe against two independent local checkouts."""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile


def prepare(directory, name, checkout, dependency, path, features):
    project = directory / name
    project.mkdir()
    shutil.copyfile(checkout / "Cargo.lock", project / "Cargo.lock")
    shutil.copyfile(Path(__file__).with_suffix(".rs"), project / "main.rs")
    (project / "Cargo.toml").write_text(
        f"""[workspace]
[package]
name = "{name}-probe"
version = "0.1.0"
edition = "2024"
[[bin]]
name = "{name}-probe"
path = "main.rs"
[features]
oxide = []
[dependencies]
{dependency} = {{ path = {json.dumps(str(path), ensure_ascii=False)}, default-features = {features} }}
""",
        encoding="utf-8",
    )
    command = ["cargo", "run", "--quiet", "--release"]
    if name == "oxide":
        command.extend(["--features", "oxide"])
    return project, command


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("oxide", type=Path, help="trusted QuickJS-Oxide checkout")
    args = parser.parse_args()
    otter = Path(__file__).resolve().parents[1]
    oxide = args.oxide.resolve()
    with tempfile.TemporaryDirectory() as tmp:
        projects = [
            prepare(Path(tmp), "otter", otter, "otter-runtime",
                    otter / "crates/otter-runtime", "false"),
            prepare(Path(tmp), "oxide", oxide, "quickjs-oxide", oxide, "true"),
        ]
        for trial in range(3):
            for project, command in projects:
                print(f"{project.name} trial {trial + 1}", flush=True)
                subprocess.run(command, cwd=project, check=True)
            projects.reverse()


if __name__ == "__main__":
    main()
