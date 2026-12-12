//! CLI integration coverage for the unified `otter run` execution path.
//!
//! # Contents
//! - Direct file shorthand and explicit `run` file execution.
//! - CommonJS entry identity, nested parents and source paths passed as data.
//! - Package script execution through the runtime path.
//! - Workspace package bin execution through the runtime path.
//!
//! # Invariants
//! - These tests invoke the built `otter` binary instead of private helpers.
//! - Script and bin execution must observe Node-like `process.argv` and
//!   project-root `process.cwd()` without shell subprocess fallback.

use std::process::Command;

use serde_json::Value;

fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("crate lives under workspace crates/")
        .to_path_buf()
}

fn otter_command(root: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_otter"));
    command.current_dir(root);
    command
}

fn assert_success(output: std::process::Output) {
    assert!(
        output.status.success(),
        "otter failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn file_shorthand_and_run_use_same_runtime_argv_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("entry.ts"),
        r#"
function fail() { process.exit(41); }
if (process.argv[1].indexOf("entry.ts") === -1) fail();
if (process.argv[2] !== "alpha") fail();
"#,
    )
    .expect("write entry");

    let shorthand = otter_command(tmp.path())
        .arg("entry.ts")
        .arg("alpha")
        .output()
        .expect("run otter shorthand");
    assert_success(shorthand);

    let explicit = otter_command(tmp.path())
        .arg("run")
        .arg("entry.ts")
        .arg("alpha")
        .output()
        .expect("run otter run");
    assert_success(explicit);
}

#[test]
fn shorthand_loads_esm_and_commonjs_javascript_and_typescript() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().canonicalize().expect("canonical root");
    std::fs::write(
        root.join("package.json"),
        r#"{"private":true,"scripts":{"dev":"otter entry.cts"}}"#,
    )
    .expect("write root package");
    for (name, source) in [
        ("dep.mjs", "export const value = 42;"),
        ("dep.cjs", "module.exports = 42;"),
        (
            "dep.cts",
            "const value: number = 42; module.exports = value;",
        ),
        (
            "entry.mjs",
            "import { value } from './dep.mjs'; console.log(value, process.argv[2]);",
        ),
        (
            "entry.cjs",
            "const value = require('./dep.cjs'); console.log(value, process.argv[2]);",
        ),
        (
            "entry.mts",
            "import { value } from './dep.mjs'; const n: number = value; console.log(n, process.argv[2]);",
        ),
        (
            "entry.cts",
            "const value: number = require('./dep.cts'); console.log(value, process.argv[2]);",
        ),
        (
            "mixed.mjs",
            "import { createRequire } from 'node:module'; const require = createRequire(import.meta.url); console.log(require('./dep.cjs'), process.argv[2]);",
        ),
    ] {
        std::fs::write(root.join(name), source).expect("write file");
    }
    for (dir, package_type, source) in [
        (
            "esm",
            "module",
            "import { value } from '../dep.mjs'; console.log(value, process.argv[2]);",
        ),
        (
            "cjs",
            "commonjs",
            "const value = require('../dep.cjs'); console.log(value, process.argv[2]);",
        ),
    ] {
        let dir = root.join(dir);
        std::fs::create_dir(&dir).expect("mkdir project");
        std::fs::write(
            dir.join("package.json"),
            format!(r#"{{"type":"{package_type}"}}"#),
        )
        .expect("write package");
        std::fs::write(dir.join("entry.js"), source).expect("write entry");
    }
    for file in [
        "entry.mjs",
        "entry.cjs",
        "entry.mts",
        "entry.cts",
        "mixed.mjs",
        "esm/entry.js",
        "cjs/entry.js",
    ] {
        let output = otter_command(&root)
            .arg(file)
            .arg("alpha")
            .output()
            .expect("run direct entry");
        assert_success(output.clone());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "42 alpha",
            "{file}"
        );
    }
    let output = otter_command(&root)
        .args(["dev", "alpha"])
        .output()
        .expect("run package script");
    assert_success(output.clone());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42 alpha");
}

#[test]
fn commonjs_entry_and_its_children_share_the_main_record() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::write(root.join("package.json"), r#"{"type":"commonjs"}"#).unwrap();
    std::fs::write(
        root.join("app.js"),
        r#"
        if (require.main === module) {
            if (module.id !== "." || module.parent !== null || module.loaded)
                throw new Error("entry identity");
            if (process.mainModule !== module || require.cache[__filename] !== module ||
                module.filename !== __filename || module.path !== __dirname ||
                process.argv[1] !== __filename)
                throw new Error("entry filename");
            const { createRequire } = require("node:module");
            const local = createRequire(__filename);
            if (local.main !== module) throw new Error("createRequire main");
            const child = require("./child.cjs");
            if (child.parent !== module || !child.loaded || child !== local("./child.cjs"))
                throw new Error("first parent");
            console.log(JSON.stringify(process.argv.slice(2)));
        }
        "#,
    )
    .unwrap();
    std::fs::write(
        root.join("child.cjs"),
        r#"
        if (require.main === module || require.main !== module.parent ||
            module.id !== __filename || module.filename !== __filename ||
            require("./app.js") !== require.main.exports)
            throw new Error("child identity");
        if (require("./grandchild.cjs") !== module) throw new Error("grandchild parent");
        module.exports = module;
        "#,
    )
    .unwrap();
    std::fs::write(
        root.join("grandchild.cjs"),
        r#"
        if (module.parent.parent !== require.main) throw new Error("grandchild main");
        module.exports = module.parent;
        "#,
    )
    .unwrap();
    std::fs::write(
        root.join("input.js"),
        "throw new Error('data file executed');",
    )
    .unwrap();
    let direct = otter_command(root)
        .args([
            "./app.js",
            "input.js",
            "--mode",
            "two words",
            "--",
            "--help",
        ])
        .output()
        .expect("direct CommonJS invocation");
    assert_success(direct.clone());
    assert_eq!(
        String::from_utf8_lossy(&direct.stdout).trim(),
        r#"["input.js","--mode","two words","--","--help"]"#
    );
    let run = otter_command(root)
        .args(["run", "app.js", "alpha"])
        .output()
        .expect("explicit CommonJS invocation");
    assert_success(run.clone());
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), r#"["alpha"]"#);
}

#[test]
fn run_accepts_multiple_source_files_as_shell_sequence() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("base.js"), "var shared = 40;\n").expect("write base");
    std::fs::write(
        tmp.path().join("suite.js"),
        r#"
function fail() { process.exit(45); }
if (shared + 2 !== 42) fail();
if (process.argv[1].indexOf("base.js") === -1) fail();
if (process.argv[2].indexOf("suite.js") === -1) fail();
if (process.argv[3] !== "tail-arg") fail();
"#,
    )
    .expect("write suite");

    let output = otter_command(tmp.path())
        .arg("run")
        .arg("base.js")
        .arg("suite.js")
        .arg("tail-arg")
        .output()
        .expect("run multi-file sequence");
    assert_success(output);
}

#[test]
fn run_fixture_covers_ts_imports_workspace_import_and_json_module() {
    let fixture = repo_root().join("tests/fixtures/pkg/development-loop");

    let output = otter_command(&fixture)
        .arg("run")
        .arg("entry.ts")
        .output()
        .expect("run fixture entry");
    assert_success(output);
}

#[test]
fn package_script_runs_file_through_runtime_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("scripts")).expect("mkdir scripts");
    std::fs::write(
        tmp.path().join("package.json"),
        r#"{"name":"app","type":"module","scripts":{"check":"node scripts/check.ts from-script"}}"#,
    )
    .expect("write package");
    let cwd = tmp.path().canonicalize().expect("canonical cwd");
    let cwd_literal = serde_json::to_string(&cwd.to_string_lossy()).expect("json cwd");
    std::fs::write(
        tmp.path().join("scripts/check.ts"),
        format!(
            r#"
function fail() {{ process.exit(42); }}
if (process.cwd() !== {cwd_literal}) fail();
if (process.argv[1].indexOf("check.ts") === -1) fail();
if (process.argv[2] !== "from-script") fail();
if (process.argv[3] !== "from-cli") fail();
"#
        ),
    )
    .expect("write script");

    let output = otter_command(tmp.path())
        .arg("run")
        .arg("check")
        .arg("from-cli")
        .output()
        .expect("run package script");
    assert_success(output);
}

#[test]
fn failing_run_script_emits_stable_json_diagnostic() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("boom.ts"),
        r#"throw new Error("stable boom");"#,
    )
    .expect("write boom");

    let output = otter_command(tmp.path())
        .arg("--json")
        .arg("run")
        .arg("boom.ts")
        .output()
        .expect("run failing script");

    assert!(
        !output.status.success(),
        "expected failure\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value =
        serde_json::from_slice(&output.stderr).expect("stderr is JSON diagnostic envelope");
    assert_eq!(envelope["error"]["kind"], "runtime");
    assert_eq!(envelope["error"]["diagnostic"]["code"], "UNCAUGHT");
}

#[test]
fn workspace_package_bin_runs_through_runtime_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("packages/tool")).expect("mkdir package");
    std::fs::write(
        tmp.path().join("package.json"),
        r#"{"name":"app","type":"module","workspaces":["packages/*"]}"#,
    )
    .expect("write root package");
    std::fs::write(
        tmp.path().join("packages/tool/package.json"),
        r#"{"name":"tool","version":"1.0.0","type":"module","bin":"./tool.ts"}"#,
    )
    .expect("write tool package");
    std::fs::write(
        tmp.path().join("packages/tool/tool.ts"),
        r#"
function fail() { process.exit(43); }
if (process.argv[1].indexOf("tool.ts") === -1) fail();
if (process.argv[2] !== "from-cli") fail();
"#,
    )
    .expect("write tool");

    let output = otter_command(tmp.path())
        .arg("run")
        .arg("--bin")
        .arg("tool")
        .arg("from-cli")
        .output()
        .expect("run workspace bin");
    assert_success(output);
}

#[test]
fn package_script_resolves_bare_local_bin_command() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("packages/tool")).expect("mkdir package");
    std::fs::write(
        tmp.path().join("package.json"),
        r#"{"name":"app","type":"module","workspaces":["packages/*"],"scripts":{"use-tool":"tool from-script"}}"#,
    )
    .expect("write root package");
    std::fs::write(
        tmp.path().join("packages/tool/package.json"),
        r#"{"name":"tool","version":"1.0.0","type":"module","bin":"./tool.ts"}"#,
    )
    .expect("write tool package");
    std::fs::write(
        tmp.path().join("packages/tool/tool.ts"),
        r#"
function fail() { process.exit(44); }
if (process.argv[1].indexOf("tool.ts") === -1) fail();
if (process.argv[2] !== "from-script") fail();
if (process.argv[3] !== "from-cli") fail();
"#,
    )
    .expect("write tool");

    let output = otter_command(tmp.path())
        .arg("run")
        .arg("use-tool")
        .arg("from-cli")
        .output()
        .expect("run package script local bin");
    assert_success(output);
}
